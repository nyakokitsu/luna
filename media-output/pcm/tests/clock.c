/* Exercise the PCM pump with a measurable DAC timeline, arbitrary startup
 * latency, oscillator error, partial writes and a deliberately broken sink. */
#define _GNU_SOURCE
#define main group_client_main
#include "../group-pcm.c"
#undef main
#include <assert.h>
#include <math.h>
#include <unistd.h>

static int64_t now_ns, launch, trigger, written;
static double actual_rate, worst_ms;
static int pulses, was_high, fail_clock, partial;
static const int capacity = 7680;

int __wrap_clock_gettime(clockid_t id, struct timespec *t) {
    assert(id == CLOCK_MONOTONIC);
    t->tv_sec = now_ns / 1000000000;
    t->tv_nsec = now_ns % 1000000000;
    return 0;
}

static int64_t played(void) {
    return trigger < 0 ? 0 : (int64_t)((now_ns - trigger) * actual_rate / 1e9);
}

int snd_pcm_avail_delay(snd_pcm_t *pcm, snd_pcm_sframes_t *avail, snd_pcm_sframes_t *delay) {
    (void)pcm;
    if (fail_clock) return -EPIPE;
    *delay = written - played();
    *avail = capacity - *delay;
    return 0;
}

int snd_pcm_wait(snd_pcm_t *pcm, int timeout) {
    (void)pcm;
    (void)timeout;
    now_ns += 5000000;
    return 1;
}

snd_pcm_state_t snd_pcm_state(snd_pcm_t *pcm) {
    (void)pcm;
    return trigger < 0 ? SND_PCM_STATE_PREPARED : SND_PCM_STATE_RUNNING;
}

snd_pcm_sframes_t snd_pcm_writei(snd_pcm_t *pcm, const void *buf, snd_pcm_uframes_t n) {
    (void)pcm;
    const frame *frames = buf;
    if (partial && n > 100) n = 100;
    for (size_t i = 0; i < n; ++i) {
        int high = frames[i].ch[0] > 10000;
        if (high && !was_high) {
            double at_ms = (double)(trigger - launch) / 1e6 + (written + (int64_t)i) * 1000.0 / actual_rate;
            double error_ms = fabs(at_ms - 1000.0 * pulses);
            if (error_ms > worst_ms) worst_ms = error_ms;
            ++pulses;
        }
        was_high = high;
    }
    written += n;
    if (trigger < 0 && written >= capacity) trigger = now_ns;
    return n;
}

int snd_pcm_drain(snd_pcm_t *pcm) {
    (void)pcm;
    return 0;
}

int main(void) {
    FILE *input = tmpfile();
    assert(input);
    frame song[BLOCK];
    for (int i = 0; i < 12000; ++i) {
        memset(song, 0, sizeof(song));
        if (i % 100 == 0) {
            for (int j = 0; j < 20; ++j) song[j].ch[0] = song[j].ch[1] = 30000;
        }
        assert(fwrite(song, sizeof(frame), BLOCK, input) == BLOCK);
    }
    for (int i = 0; i < 4; ++i) {
        rewind(input);
        assert(dup2(fileno(input), STDIN_FILENO) >= 0);
        clearerr(stdin);
        now_ns = 1000000000;
        launch = now_ns + (350 + i * 110) * 1000000;
        trigger = -1;
        written = pulses = was_high = 0;
        worst_ms = 0;
        partial = (i == 3);
        actual_rate = RATE * (1 + (i - 1.5) * .00014);
        assert(pump(NULL, launch) == 0 && pulses == 120);
        printf("clock %d: %.3f ms maximum pulse error\n", i, worst_ms);
        assert(worst_ms < 4.5);
    }
    fail_clock = 1;
    assert(pump(NULL, now_ns) == -EPIPE);
    fail_clock = 0;
    now_ns += 2000000000;
    trigger = -1;
    written = 0;
    assert(pump(NULL, now_ns - 100000000) == -ETIME);
    stop_requested(SIGTERM);
    assert(pump(NULL, now_ns) == -ECANCELED);
    fclose(input);
    return 0;
}
