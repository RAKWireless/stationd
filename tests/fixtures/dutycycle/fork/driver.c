/* Runs LoRa Basics Station's EU868 duty-cycle code, src/dutycycle.c and
 * _calcAirTime from src/s2e.c, as run.sh fetches them from a checkout of
 * xoseperez/basicstation, on stationd's parity case list.
 *
 *   driver decide  < parity.tsv   the C station's decision for every row
 *   driver replay  < parity.tsv   stationd's sent frames, checked on air
 *   driver airtime                the C station's airtime table
 *
 * The case list has one frame attempt per row, tab-separated:
 *
 *   scenario decide_us start_us freq_hz eirp_ddbm sf bw_hz len nodc
 *   air_us fork fork_at stationd
 *
 * sf 0 is FSK. Each scenario starts from an empty history. Lines starting
 * with '#', and empty lines, are copied as they are.
 *
 * decide: the C station checks a frame when it queues it and again when it
 * starts, and records it once it is on air. So every row is checked at
 * decide_us and at start_us, with the frames that started before recorded,
 * and events are handled in time order: a frame decided later but starting
 * earlier goes on air first. It fills air_us, fork (A sent, D refused for
 * duty cycle, N no band) and fork_at (decide, start, or - when sent).
 *
 * replay: per scenario, the rows stationd sent (stationd A), each checked at
 * its start by the C station's rule and then recorded, in order of start.
 * Every failure is printed; there should be none.
 */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "rt.h"
#include "s2conf.h"
#include "dutycycle.h"
#include "airtime.inc"

enum { MAX_ROWS = 8192, MAX_LINE = 512 };

typedef struct {
    char line[MAX_LINE];   // as read, for comments and blank lines
    int  isRow;
    char scenario[64];
    ustime_t decide, start;
    u4_t freq;
    int  eirp, sf, bwHz, len, nodc;
    char stationd[8];
    // filled by decide
    ustime_t air;
    char fork;
    const char* forkAt;
    int  band, queued;
} row_t;

static row_t rows[MAX_ROWS];
static int nrows;

static ustime_t airtimeOf (int sf, int bwHz, int len) {
    if( sf == 0 )
        return _calcAirTime(RPS_FSK, (u1_t)len, 1, 0);
    int bw = bwHz == 125000 ? BW125 : bwHz == 250000 ? BW250 : bwHz == 500000 ? BW500 : -1;
    if( sf < 7 || sf > 12 || bw < 0 || len < 0 || len > 255 ) {
        fprintf(stderr, "error: no airtime for SF%d %d Hz, %d bytes\n", sf, bwHz, len);
        exit(1);
    }
    return _calcAirTime(rps_make(SF12 + (12 - sf), bw), (u1_t)len, 1, 0);
}

static void readRows () {
    char buf[MAX_LINE];
    while( fgets(buf, sizeof buf, stdin) ) {
        if( nrows == MAX_ROWS ) {
            fprintf(stderr, "error: more than %d lines\n", MAX_ROWS);
            exit(1);
        }
        row_t* r = &rows[nrows++];
        memset(r, 0, sizeof *r);
        buf[strcspn(buf, "\r\n")] = 0;
        strcpy(r->line, buf);
        if( buf[0] == '#' || buf[strspn(buf, " \t")] == 0 )
            continue;
        long long decide, start;
        unsigned freq;
        char air[32], fork[8], forkAt[16];
        int n = sscanf(buf, "%63s %lld %lld %u %d %d %d %d %d %31s %7s %15s %7s",
                       r->scenario, &decide, &start, &freq, &r->eirp, &r->sf, &r->bwHz,
                       &r->len, &r->nodc, air, fork, forkAt, r->stationd);
        if( n != 13 ) {
            fprintf(stderr, "error: line %d has %d of 13 columns: %s\n", nrows, n, buf);
            exit(1);
        }
        r->isRow = 1;
        r->decide = decide;
        r->start = start;
        r->freq = freq;
        r->air = airtimeOf(r->sf, r->bwHz, r->len);
        r->band = dc_band(r->freq, (s2_t)r->eirp);
    }
}

typedef struct { ustime_t t; int row; int start; } event_t;

static int byTime (const void* a, const void* b) {
    const event_t* x = a;
    const event_t* y = b;
    if( x->t != y->t ) return x->t < y->t ? -1 : 1;
    if( x->row != y->row ) return x->row < y->row ? -1 : 1;
    return x->start - y->start;
}

static int fits (const row_t* r) {
    return r->nodc || dc_canTx(0, r->band, r->start, r->air);
}

static int sameScenario (int i, int j) {
    return rows[i].isRow && rows[j].isRow && strcmp(rows[i].scenario, rows[j].scenario) == 0;
}

/* Index of the first row of each scenario, in order of appearance. */
static int firstOfScenario (int i) {
    for( int j=0; j < i; j++ )
        if( sameScenario(i, j) )
            return 0;
    return rows[i].isRow;
}

static void decide () {
    static event_t ev[2*MAX_ROWS];
    for( int i=0; i < nrows; i++ ) {
        if( !firstOfScenario(i) )
            continue;
        int n = 0;
        for( int j=i; j < nrows; j++ ) {
            if( !sameScenario(i, j) )
                continue;
            ev[n++] = (event_t){ rows[j].decide, j, 0 };
            ev[n++] = (event_t){ rows[j].start,  j, 1 };
        }
        qsort(ev, n, sizeof ev[0], byTime);
        dc_reset();
        for( int k=0; k < n; k++ ) {
            row_t* r = &rows[ev[k].row];
            if( !ev[k].start ) {
                if( r->band == DC_NOBAND ) {
                    r->fork = 'N'; r->forkAt = "decide";
                } else if( fits(r) ) {
                    r->queued = 1;
                } else {
                    r->fork = 'D'; r->forkAt = "decide";
                }
            } else if( r->queued ) {
                if( fits(r) ) {
                    dc_record(0, r->band, r->start, r->air);
                    r->fork = 'A'; r->forkAt = "-";
                } else {
                    r->fork = 'D'; r->forkAt = "start";
                }
            }
        }
    }
    for( int i=0; i < nrows; i++ ) {
        row_t* r = &rows[i];
        if( !r->isRow ) {
            printf("%s\n", r->line);
            continue;
        }
        printf("%s\t%lld\t%lld\t%u\t%d\t%d\t%d\t%d\t%d\t%lld\t%c\t%s\t%s\n",
               r->scenario, (long long)r->decide, (long long)r->start, r->freq, r->eirp,
               r->sf, r->bwHz, r->len, r->nodc, (long long)r->air, r->fork, r->forkAt,
               r->stationd);
    }
}

static int byStart (const void* a, const void* b) {
    const row_t* x = &rows[*(const int*)a];
    const row_t* y = &rows[*(const int*)b];
    if( x->start != y->start ) return x->start < y->start ? -1 : 1;
    return *(const int*)a - *(const int*)b;
}

static int replay () {
    static int sent[MAX_ROWS];
    int scenarios = 0, frames = 0, failures = 0;
    for( int i=0; i < nrows; i++ ) {
        if( !firstOfScenario(i) )
            continue;
        scenarios += 1;
        int n = 0;
        for( int j=i; j < nrows; j++ )
            if( sameScenario(i, j) && strcmp(rows[j].stationd, "A") == 0 )
                sent[n++] = j;
        qsort(sent, n, sizeof sent[0], byStart);
        dc_reset();
        for( int k=0; k < n; k++ ) {
            row_t* r = &rows[sent[k]];
            frames += 1;
            if( r->band == DC_NOBAND || !fits(r) ) {
                failures += 1;
                printf("FAIL %s: frame at %lld us, %lld us in band %s, %lld us used in the hour\n",
                       r->scenario, (long long)r->start, (long long)r->air, dc_bandName(r->band),
                       (long long)dc_used(0, r->band, r->start + r->air));
            }
            dc_record(0, r->band, r->start, r->air);
        }
    }
    printf("replay: %d scenarios, %d frames sent by stationd, %d refused by the C station's rule on air\n",
           scenarios, frames, failures);
    return failures ? 1 : 0;
}

static void airtimeTable () {
    printf("# The C station's _calcAirTime in us, no CRC, preamble 8: SF, bandwidth in Hz,\n");
    printf("# then payloads of 0 to 255 bytes. SF 0 is FSK at 50 kbit/s.\n");
    static const int bws[] = { 125000, 250000, 500000 };
    for( int sf=7; sf <= 12; sf++ ) {
        for( int b=0; b < 3; b++ ) {
            printf("%d\t%d", sf, bws[b]);
            for( int len=0; len <= 255; len++ )
                printf("\t%lld", (long long)airtimeOf(sf, bws[b], len));
            printf("\n");
        }
    }
    printf("0\t0");
    for( int len=0; len <= 255; len++ )
        printf("\t%lld", (long long)airtimeOf(0, 0, len));
    printf("\n");
}

int main (int argc, char** argv) {
    const char* mode = argc > 1 ? argv[1] : "";
    if( strcmp(mode, "airtime") == 0 ) {
        airtimeTable();
        return 0;
    }
    if( strcmp(mode, "decide") == 0 ) {
        readRows();
        decide();
        return 0;
    }
    if( strcmp(mode, "replay") == 0 ) {
        readRows();
        return replay();
    }
    fprintf(stderr, "usage: driver decide|replay|airtime\n");
    return 2;
}
