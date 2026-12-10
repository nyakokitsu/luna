/* Clocked group output. Uses the same default PCM and volume path as aplay.
 * Measure this client's queued frames, not the shared dmix hardware counter.
 * stdin is stereo S16LE/48 kHz. No new firmware service or mixer control. */
#include <alsa/asoundlib.h>
#include <errno.h>
#include <inttypes.h>
#include <limits.h>
#include <stdint.h>
#include <stdio.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#define RATE 48000
#define BLOCK 480
#define MAX_STEP 4

typedef struct { int16_t ch[2]; } frame;

static volatile sig_atomic_t stopping;
static void stop_requested(int signal_number) {
    (void)signal_number;
    stopping = 1;
}

static int64_t monotonic_ns(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) < 0) exit(1);
    return (int64_t)ts.tv_sec * 1000000000 + ts.tv_nsec;
}

static int pump(snd_pcm_t *pcm, int64_t start) {
    frame input[BLOCK + MAX_STEP], out[BLOCK];
    const frame silence[BLOCK] = {0};
    int started = 0, lock_samples = 0;
    int64_t source = 0, next_log = RATE;
    double filtered = 0;
    for (;;) {
        if (stopping) return -ECANCELED;
        if (started) {
            int next = fgetc(stdin);
            if (next == EOF) {
                if (stopping) return -ECANCELED;
                if (ferror(stdin)) return -EIO;
                break;
            }
            if (ungetc(next, stdin) == EOF) return -EIO;
        }
        snd_pcm_sframes_t avail, delay;
        int rc = snd_pcm_avail_delay(pcm, &avail, &delay);
        if (rc < 0) return rc;
        if (snd_pcm_state(pcm) == SND_PCM_STATE_PREPARED && avail > 0 && avail < BLOCK) {
            snd_pcm_sframes_t n = snd_pcm_writei(pcm, silence, avail);
            if (n <= 0) return n < 0 ? (int)n : -EIO;
            continue;
        }
        if (avail < BLOCK) {
            rc = snd_pcm_wait(pcm, 500);
            if (rc <= 0) return rc < 0 ? rc : -ETIMEDOUT;
            continue;
        }
        if (delay < 0 || delay > RATE / 2) return -EPIPE;
        int64_t ns = monotonic_ns() - start;
        int64_t expected = ns * RATE / 1000000000 + delay;
        if (!started && expected < 0) {
            int count = expected <= -BLOCK ? BLOCK : (int)-expected;
            snd_pcm_sframes_t n = snd_pcm_writei(pcm, silence, count);
            if (n <= 0) return n < 0 ? (int)n : -EIO;
            continue;
        }
        if (!started && (expected > RATE / 20 || snd_pcm_state(pcm) != SND_PCM_STATE_RUNNING)) return -ETIME;
        started = 1;
        /* Independent oscillators can drift even after a perfect first frame.
         * Average period-boundary jitter; change up to four frames per block
         * by interpolation rather than inserting a sudden click or a pause. */
        double error = (double)(expected - source);
        filtered += (error - filtered) * 0.02;
        if (++lock_samples > 200 && (filtered > RATE / 8 || filtered < -RATE / 8)) return -ETIME;
        int step = (int)(filtered / 96.0);
        if (step > MAX_STEP) step = MAX_STEP;
        if (step < -MAX_STEP) step = -MAX_STEP;
        int need = BLOCK + step;
        size_t got = fread(input, sizeof(frame), need, stdin);
        if (stopping) return -ECANCELED;
        if (ferror(stdin)) return -EIO;
        if (got == 0) break;
        int count = got == (size_t)need ? BLOCK : (int)got;
        const frame *samples = input;
        if (count != (int)got) {
            for (int i = 0; i < count; ++i) {
                int phase = i * ((int)got - 1), ix = phase / (count - 1), frac = phase % (count - 1);
                int next = ix + (ix + 1 < (int)got);
                for (int c = 0; c < 2; ++c)
                    out[i].ch[c] = (input[ix].ch[c] * (count - 1 - frac) + input[next].ch[c] * frac) / (count - 1);
            }
            samples = out;
        }
        for (int off = 0; off < count;) {
            snd_pcm_sframes_t n = snd_pcm_writei(pcm, samples + off, count - off);
            if (n <= 0) return n < 0 ? (int)n : -EIO;
            off += (int)n;
        }
        if (source >= next_log) {
            fprintf(stderr, "Luna: PCM clock at_ms=%" PRId64 " error_us=%.0f filtered_us=%.0f delay=%ld\n",
                    source * 1000 / RATE, error * 1000000 / RATE, filtered * 1000000 / RATE, (long)delay);
            next_log += 5 * RATE;
        }
        source += got;
        if (got < (size_t)need) break;
    }
    return snd_pcm_drain(pcm);
}

/* Solo has no group clock. Keep all source frames and let the default PCM's
 * Master and rate determine playback. A terminal stop drops the pending queue. */
static void stop_immediate(int signal_number) {
    int saved = errno;
    if (!stopping) close(STDIN_FILENO); /* Wake fread even if no more input arrives. */
    stop_requested(signal_number);
    errno = saved;
}

static int play_immediate(snd_pcm_t *pcm) {
    frame samples[1024];
    while (!stopping) {
        size_t bytes = fread(samples, 1, sizeof(samples), stdin);
        if (stopping) return -ECANCELED;
        if (ferror(stdin) || bytes % sizeof(frame)) return -EIO;
        if (!bytes) return snd_pcm_drain(pcm);
        size_t frames = bytes / sizeof(frame);
        int recovered = 0;
        for (size_t offset = 0; offset < frames && !stopping;) {
            snd_pcm_sframes_t n = snd_pcm_writei(pcm, samples + offset, frames - offset);
            /* An underrun consumed the previous queue. Solo can restart with
             * the first unwritten frame; groups must still fail on clock loss. */
            if (n == -EPIPE && !stopping && !recovered) {
                int rc = snd_pcm_prepare(pcm);
                if (rc < 0) return rc;
                recovered = 1;
                continue;
            }
            if (n <= 0) return n < 0 ? (int)n : -EIO;
            recovered = 0;
            offset += (size_t)n;
        }
    }
    return -ECANCELED;
}

static int parse_start(const char *text, int64_t *start) {
    char *end;
    int64_t now = monotonic_ns();
    errno = 0;
    int64_t value = strtoll(text, &end, 10);
    if (errno || end == text || *end || value < now + 50000000 || value > now + 3000000000LL)
        return -EINVAL;
    *start = value;
    return 0;
}

/* The network group picks its deadline only when every output is configured.
 * Read the header on the same stdio stream as the samples to retain read-ahead. */
static int await_start(int fd, int64_t *start) {
    char line[32];
    const char ready[] = "ready\n";
    if (write(fd, ready, sizeof(ready) - 1) != (ssize_t)(sizeof(ready) - 1)) return -EIO;
    close(fd);
    if (!fgets(line, sizeof(line), stdin)) return -ECANCELED;
    char *newline = strchr(line, '\n');
    if (!newline) return -EINVAL;
    *newline = '\0';
    return parse_start(line, start);
}

int decode_firmware(void);

int main(int argc, char **argv) {
    if (argc == 2 && strcmp(argv[1], "decode-firmware") == 0) return decode_firmware();
    if (argc != 2 && argc != 3) return 2;
    int prepared = strcmp(argv[1], "prepare") == 0;
    int immediate = strcmp(argv[1], "now") == 0;
    int reply = STDOUT_FILENO;
    if (argc == 3) {
        char *end;
        long fd = strtol(argv[2], &end, 10);
        if (!prepared || *end || fd < 3 || fd > INT_MAX) return 2;
        reply = (int)fd;
    }
    int64_t start = 0;
    if (!immediate && !prepared && parse_start(argv[1], &start) != 0) return 2;
    struct sigaction action = {0};
    action.sa_handler = immediate ? stop_immediate : stop_requested;
    sigemptyset(&action.sa_mask);
    if (sigaction(SIGTERM, &action, NULL) < 0 || sigaction(SIGINT, &action, NULL) < 0) return 1;
    snd_pcm_t *pcm;
    int rc = snd_pcm_open(&pcm, "default", SND_PCM_STREAM_PLAYBACK, immediate ? SND_PCM_NONBLOCK : 0);
    if (rc >= 0) {
        /* Leave room for scheduler jitter; the pump subtracts the actual queue
         * from the launch lead. Retain the former setup on constrained devices. */
        if (prepared)
            rc = snd_pcm_set_params(pcm, SND_PCM_FORMAT_S16_LE, SND_PCM_ACCESS_RW_INTERLEAVED, 2, RATE, 1, 250000);
        if (!prepared || rc < 0)
            rc = snd_pcm_set_params(pcm, SND_PCM_FORMAT_S16_LE, SND_PCM_ACCESS_RW_INTERLEAVED, 2, RATE, 1, 120000);
        /* Fail promptly on a busy solo output; block normally on writes once open. */
        if (rc >= 0 && immediate) rc = snd_pcm_nonblock(pcm, 0);
        if (rc >= 0 && prepared) rc = await_start(reply, &start);
        if (rc >= 0) rc = immediate ? play_immediate(pcm) : pump(pcm, start);
        if (immediate && stopping) rc = -ECANCELED;
        if (rc < 0) snd_pcm_drop(pcm);
        snd_pcm_close(pcm);
    }
    if (rc < 0 && !stopping) fprintf(stderr, "Luna: PCM: %s\n", snd_strerror(rc));
    return rc < 0;
}
