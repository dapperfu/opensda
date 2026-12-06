/*
 * led_blink_sil.c - software-in-the-loop (SIL) model of the RGB LED blink
 * of LED_Blink_XCP_MPC5744P, running on FreeRTOS under the POSIX (Linux) port.
 *
 * The blink logic is the one of src/main.c. The hardware is replaced by:
 *   - virtual LED pins: every change is logged with its FreeRTOS tick and a
 *     CLOCK_MONOTONIC wall-clock time stamp
 *   - a probe task that samples the pins every 10 ms (the XCP loop period)
 *   - a driver task that changes red_rate at 5 s (an XCP DOWNLOAD)
 * At 10 s the log is written to stdout as CSV: t_ms,tick,signal,value
 */
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>

#include "FreeRTOS.h"
#include "task.h"

#define LED_RED         0x01U   /* same bit values as include/board.h */
#define LED_GREEN       0x02U
#define LED_BLUE        0x04U

#define RUN_MS          10000U  /* length of the simulation */
#define CHANGE_MS       5000U   /* when red_rate is changed */
#define PROBE_MS        10U     /* sampling period of the probe */
#define LOG_MAX         65536U

/* Parameters, as in src/main.c: rates in ticks, 1 tick = 1 ms nominal */
volatile TickType_t red_rate = 250U;
volatile TickType_t green_rate = 500U;
volatile TickType_t blue_rate = 1000U;
volatile bool red_enabled = true;
volatile bool green_enabled = true;
volatile bool blue_enabled = true;

/* Virtual pins and the log */
typedef enum { EV_EDGE, EV_SAMPLE, EV_PARAM } ev_kind_t;
typedef struct {
    uint64_t    t_ns;       /* wall clock */
    TickType_t  tick;       /* FreeRTOS tick */
    ev_kind_t   kind;
    uint8_t     bits;       /* EV_EDGE: the LED bit; EV_SAMPLE: all pins */
    uint8_t     on;         /* EV_EDGE: new state */
    const char *name;       /* EV_PARAM: parameter name */
    uint32_t    value;      /* EV_PARAM: new value */
} ev_t;

static ev_t     log_buf[LOG_MAX];
static uint32_t log_n;
static uint8_t  pin_state;  /* bit set = LED on */
static uint64_t t0_ns;

static uint64_t now_ns(void)
{
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static void log_ev(ev_t e)
{
    if (log_n < LOG_MAX) {
        log_buf[log_n++] = e;
    }
}

/* The board's io_leds(): drive the virtual pins, log every edge */
static void sil_io_leds(uint8_t color, TickType_t tick)
{
    static const uint8_t bit[3] = { LED_RED, LED_GREEN, LED_BLUE };
    uint8_t diff = (uint8_t)(pin_state ^ color);
    uint64_t t = now_ns();
    uint32_t i;

    for (i = 0; i < 3; i++) {
        if ((diff & bit[i]) != 0U) {
            ev_t e = { t, tick, EV_EDGE, bit[i], (uint8_t)((color & bit[i]) != 0U), NULL, 0 };
            log_ev(e);
        }
    }
    pin_state = color;
}

/* Blink task: the algorithm of blink_task() in src/main.c */
typedef struct {
    volatile TickType_t *rate;
    volatile bool       *enabled;
    uint8_t              mask;      /* LED_... */
    TickType_t           changed;   /* tick of the last change */
} blink_t;

static blink_t blinks[3];           /* filled in by main() */
#define BLINK_COUNT (sizeof blinks / sizeof blinks[0])

static void blink_task(void *arg)
{
    TickType_t wake = xTaskGetTickCount();
    TickType_t now;
    TickType_t rate;
    uint8_t color = 0;
    uint32_t i;

    (void)arg;
    for (;;) {
        now = wake;
        for (i = 0; i < BLINK_COUNT; i++) {
            blink_t *b = &blinks[i];
            rate = *b->rate;
            if (rate == 0U) {
                rate = 1U;
            }
            if (!*b->enabled) {
                color &= (uint8_t)~b->mask;
                b->changed = now - rate;
            } else if ((now - b->changed) >= rate) {
                color ^= b->mask;
                b->changed = now;
            }
        }
        sil_io_leds(color, now);
        vTaskDelayUntil(&wake, pdMS_TO_TICKS(1U));
    }
}

/* Probe: samples the pins every 10 ms, as the XCP loop does */
static void probe_task(void *arg)
{
    TickType_t wake = xTaskGetTickCount();
    (void)arg;
    for (;;) {
        ev_t e = { now_ns(), xTaskGetTickCount(), EV_SAMPLE, pin_state, 0, NULL, 0 };
        log_ev(e);
        vTaskDelayUntil(&wake, pdMS_TO_TICKS(PROBE_MS));
    }
}

/* Driver: the XCP master changes red_rate at 5 s, then the run ends at 10 s */
static void driver_task(void *arg)
{
    uint32_t i;
    (void)arg;

    vTaskDelay(pdMS_TO_TICKS(CHANGE_MS));
    red_rate = 100U;
    ev_t e = { now_ns(), xTaskGetTickCount(), EV_PARAM, 0, 0, "red_rate", 100U };
    log_ev(e);

    vTaskDelay(pdMS_TO_TICKS(RUN_MS - CHANGE_MS));

    printf("t_ms,tick,signal,value\n");
    for (i = 0; i < log_n; i++) {
        const ev_t *x = &log_buf[i];
        double t_ms = (double)(x->t_ns - t0_ns) / 1e6;
        switch (x->kind) {
        case EV_EDGE:
            printf("%.3f,%lu,%s,%u\n", t_ms, (unsigned long)x->tick,
                   (x->bits == LED_RED) ? "red" : (x->bits == LED_GREEN) ? "green" : "blue",
                   (unsigned)x->on);
            break;
        case EV_SAMPLE:
            printf("%.3f,%lu,sample,%u\n", t_ms, (unsigned long)x->tick, (unsigned)x->bits);
            break;
        case EV_PARAM:
            printf("%.3f,%lu,%s,%u\n", t_ms, (unsigned long)x->tick, x->name, (unsigned)x->value);
            break;
        }
    }
    fflush(stdout);
    exit(0);
}

int main(void)
{
    blinks[0] = (blink_t){ &blue_rate,  &blue_enabled,  LED_BLUE,  0 };
    blinks[1] = (blink_t){ &green_rate, &green_enabled, LED_GREEN, 0 };
    blinks[2] = (blink_t){ &red_rate,   &red_enabled,   LED_RED,   0 };

    xTaskCreate(blink_task,  "blink",  configMINIMAL_STACK_SIZE, NULL, 2, NULL);
    xTaskCreate(probe_task,  "probe",  configMINIMAL_STACK_SIZE, NULL, 1, NULL);
    xTaskCreate(driver_task, "driver", configMINIMAL_STACK_SIZE, NULL, 1, NULL);

    t0_ns = now_ns();
    vTaskStartScheduler();
    return 1;   /* not reached */
}
