/* The definitions of Basic Station's s2conf.h and s2e.h that its dutycycle.c
 * and _calcAirTime use, with the station's default values. */

#ifndef _s2conf_h_
#define _s2conf_h_

#include "rt.h"

enum { MAX_TXUNITS = 4 };
enum { TXPOW_SCALE = 10 };

enum { SF12, SF11, SF10, SF9, SF8, SF7, FSK, SFNIL };
enum { BW125, BW250, BW500, BWNIL };
enum { RPS_ILLEGAL = 0xFF };
enum { RPS_FSK = FSK };
typedef u1_t rps_t;
static inline int   rps_sf   (rps_t params) { return params &  0x7; }
static inline int   rps_bw   (rps_t params) { return (params >> 3) & 0x3; }
static inline rps_t rps_make (int sf, int bw) { return (sf&7) | ((bw&3)<<3); }

#endif
