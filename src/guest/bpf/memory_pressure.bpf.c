// Threshold wakeups between authoritative userspace calibrations.
// Keep the small UAPI subset here so cross builds do not need host Linux headers.
#define BPF_MAP_TYPE_ARRAY 2
#define BPF_MAP_TYPE_RINGBUF 27
#define BPF_FUNC_map_lookup_elem 1
#define BPF_FUNC_ringbuf_output 130
#define __always_inline inline __attribute__((always_inline))

#define SEC(name) __attribute__((section(name), used))
#define __uint(name, value) int (*name)[value]
#define __type(name, value) value *name

struct usage_state {
    long used_bytes;
    unsigned long long capacity_bytes;
    unsigned long long high_armed;
    unsigned long long low_armed;
};

struct pressure_event {
    unsigned long long kind;
    long used_bytes;
    unsigned long long capacity_bytes;
};

#define EVENT_HIGH 1ULL
#define EVENT_LOW 2ULL

struct {
    __uint(type, BPF_MAP_TYPE_ARRAY);
    __uint(max_entries, 1);
    __type(key, unsigned int);
    __type(value, struct usage_state);
} usage SEC(".maps");

struct {
    __uint(type, BPF_MAP_TYPE_RINGBUF);
    __uint(max_entries, 64 * 1024);
} events SEC(".maps");

static void *(*map_lookup_elem)(void *, const void *) = (void *)BPF_FUNC_map_lookup_elem;
static long (*ringbuf_output)(void *, void *, unsigned long long, unsigned long long) =
    (void *)BPF_FUNC_ringbuf_output;

struct page_args {
    unsigned long long common;
    unsigned long pfn;
    unsigned int order;
    unsigned int gfp_flags;
};

static __always_inline void account(long delta)
{
    unsigned int key = 0;
    struct usage_state *state = map_lookup_elem(&usage, &key);
    if (!state || !state->capacity_bytes)
        return;

    long raw_used = __sync_fetch_and_add(&state->used_bytes, delta) + delta;
    long used = raw_used;
    if (used < 0) {
        __sync_bool_compare_and_swap(&state->used_bytes, raw_used, 0);
        used = 0;
    }
    unsigned long long capacity = state->capacity_bytes;
    if ((unsigned long long)used < capacity * 50 / 100) {
        __sync_bool_compare_and_swap(&state->high_armed, 0ULL, 1ULL);
    }

    if ((unsigned long long)used > capacity * 60 / 100 &&
        __sync_bool_compare_and_swap(&state->high_armed, 1ULL, 0ULL)) {
        struct pressure_event event = {
            .kind = EVENT_HIGH,
            .used_bytes = used,
            .capacity_bytes = capacity,
        };
        if (ringbuf_output(&events, &event, sizeof(event), 0) != 0)
            __sync_bool_compare_and_swap(&state->high_armed, 0ULL, 1ULL);
    }

    if ((unsigned long long)used >= capacity * 35 / 100)
        __sync_bool_compare_and_swap(&state->low_armed, 0ULL, 1ULL);
    if ((unsigned long long)used < capacity * 35 / 100 &&
        __sync_bool_compare_and_swap(&state->low_armed, 1ULL, 0ULL)) {
        struct pressure_event event = {
            .kind = EVENT_LOW,
            .used_bytes = used,
            .capacity_bytes = capacity,
        };
        if (ringbuf_output(&events, &event, sizeof(event), 0) != 0)
            __sync_bool_compare_and_swap(&state->low_armed, 0ULL, 1ULL);
    }
}

SEC("tracepoint/kmem/mm_page_alloc")
int memory_page_alloc(struct page_args *args)
{
    account(4096L << args->order);
    return 0;
}

SEC("tracepoint/kmem/mm_page_free")
int memory_page_free(struct page_args *args)
{
    account(-(4096L << args->order));
    return 0;
}

char _license[] SEC("license") = "GPL";
