// Absolute guest-wide byte counters from the BoxLite kernel, after vmstat folds.
// Keep the small UAPI subset here so cross builds do not need host Linux headers.
#define BPF_MAP_TYPE_ARRAY 2
#define BPF_MAP_TYPE_RINGBUF 27
#define BPF_FUNC_map_lookup_elem 1
#define BPF_FUNC_ringbuf_output 130
#define __always_inline inline __attribute__((always_inline))

#define SEC(name) __attribute__((section(name), used))
#define __uint(name, value) int (*name)[value]
#define __type(name, value) value *name

struct anon_rss_args {
    unsigned long long common;
    unsigned long long anon_bytes;
    unsigned long long total_bytes;
};

struct watermarks {
    unsigned long long high_sent;
    unsigned long long low_level;
};

struct pressure_event {
    unsigned long long kind;
    unsigned long long anon_bytes;
    unsigned long long total_bytes;
};

#define EVENT_HIGH 1ULL
#define EVENT_LOW 2ULL
#define EVENT_LOW_PROGRESS 3ULL

struct {
    __uint(type, BPF_MAP_TYPE_ARRAY);
    __uint(max_entries, 1);
    __type(key, unsigned int);
    __type(value, struct watermarks);
} thresholds SEC(".maps");

struct {
    __uint(type, BPF_MAP_TYPE_RINGBUF);
    __uint(max_entries, 64 * 1024);
} events SEC(".maps");

static void *(*map_lookup_elem)(void *, const void *) = (void *)BPF_FUNC_map_lookup_elem;
static long (*ringbuf_output)(void *, void *, unsigned long long, unsigned long long) =
    (void *)BPF_FUNC_ringbuf_output;

static __always_inline void notify(unsigned long long *sent, unsigned long long previous,
                                   unsigned long long next, unsigned long long kind,
                                   struct anon_rss_args *args)
{
    if (!__sync_bool_compare_and_swap(sent, previous, next))
        return;
    struct pressure_event event = {
        .kind = kind,
        .anon_bytes = args->anon_bytes,
        .total_bytes = args->total_bytes,
    };
    if (ringbuf_output(&events, &event, sizeof(event), 0) != 0)
        __sync_bool_compare_and_swap(sent, next, previous);
}

SEC("tracepoint/kmem/boxlite_anon_rss")
int memory_anon_rss(struct anon_rss_args *args)
{
    unsigned long long total = args->total_bytes;
    if (!total || args->anon_bytes > total)
        return 0;

    unsigned int key = 0;
    struct watermarks *state = map_lookup_elem(&thresholds, &key);
    if (!state)
        return 0;

    // Strict crossings. Keep the high latch set throughout the 50-60% band.
    unsigned long long scaled = args->anon_bytes * 100;
    if (state->high_sent && scaled < total * 50)
        __sync_bool_compare_and_swap(&state->high_sent, 1ULL, 0ULL);
    unsigned long long previous = state->low_level;
    if (scaled >= total * 35) {
        if (previous)
            __sync_bool_compare_and_swap(&state->low_level, previous, 0ULL);
        if (scaled > total * 60 && !state->high_sent)
            notify(&state->high_sent, 0ULL, 1ULL, EVENT_HIGH, args);
    } else {
        // Guest MemAvailable may still fail the first recheck. Report further
        // drops of one percentage point without waking on every vmstat fold.
        // Level is in basis points plus one, reserving zero for a fresh crossing.
        unsigned long long level = 1ULL + scaled * 100 / total;
        if (!previous || level + 100 <= previous)
            notify(&state->low_level, previous, level,
                   previous ? EVENT_LOW_PROGRESS : EVENT_LOW, args);
        else if (level >= previous + 100)
            __sync_bool_compare_and_swap(&state->low_level, previous, level);
    }
    return 0;
}

char _license[] SEC("license") = "GPL";
