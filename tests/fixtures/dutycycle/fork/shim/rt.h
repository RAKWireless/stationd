/* The few definitions of Basic Station's rt.h that its dutycycle.c and
 * _calcAirTime use, so that they build on their own. */

#ifndef _rt_h_
#define _rt_h_

#include <stdint.h>
#include <string.h>

typedef uint8_t  u1_t;
typedef int8_t   s1_t;
typedef uint16_t u2_t;
typedef int16_t  s2_t;
typedef uint32_t u4_t;
typedef int32_t  s4_t;
typedef uint64_t uL_t;
typedef int64_t  sL_t;
typedef const char* str_t;

typedef sL_t ustime_t;

#define USTIME_MAX ((ustime_t)0x7FFFffffFFFFffff)
#define SIZE_ARRAY(a) (sizeof(a)/sizeof((a)[0]))
#define rt_seconds(n) ((ustime_t)((n)*(ustime_t)1000000))

#endif
