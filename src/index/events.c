// A single bounded, synchronous FSEvents replay on the search worker.
#include <CoreServices/CoreServices.h>
#include <dispatch/dispatch.h>
#include <fcntl.h>
#include <string.h>
#include <unistd.h>

typedef void (*emit_fn)(void *, const char *, uint32_t);
struct replay {
    void *context;
    emit_fn emit;
    const char *marker;
    dispatch_semaphore_t history;
    dispatch_semaphore_t seen;
};

static void receive(ConstFSEventStreamRef stream, void *info, size_t count,
                    void *paths, const FSEventStreamEventFlags flags[],
                    const FSEventStreamEventId ids[]) {
    (void)stream;
    (void)ids;
    struct replay *state = info;
    for (size_t i = 0; i < count; i++) {
        const char *path = ((char **)paths)[i];
        if (flags[i] & kFSEventStreamEventFlagHistoryDone) {
            dispatch_semaphore_signal(state->history);
        } else if (!strcmp(path, state->marker)) {
            dispatch_semaphore_signal(state->seen);
        } else {
            state->emit(state->context, path, flags[i]);
        }
    }
}

static void drained(void *unused) { (void)unused; }

bool coderg_replay(const char *root, const char *marker_dir, const char *marker,
                   uint64_t since, uint64_t timeout_ns, emit_fn emit, void *context) {
    dispatch_time_t deadline = dispatch_time(DISPATCH_TIME_NOW, timeout_ns);
    CFStringRef paths[] = {
        CFStringCreateWithCString(NULL, root, kCFStringEncodingUTF8),
        CFStringCreateWithCString(NULL, marker_dir, kCFStringEncodingUTF8)
    };
    if (!paths[0] || !paths[1]) {
        if (paths[0]) CFRelease(paths[0]);
        if (paths[1]) CFRelease(paths[1]);
        return false;
    }
    CFArrayRef roots = CFArrayCreate(NULL, (const void **)paths, 2, &kCFTypeArrayCallBacks);
    CFRelease(paths[0]);
    CFRelease(paths[1]);
    struct replay state = {context, emit, marker, dispatch_semaphore_create(0),
                           dispatch_semaphore_create(0)};
    FSEventStreamContext ctx = {0, &state, NULL, NULL, NULL};
    FSEventStreamRef stream = FSEventStreamCreate(
        NULL, receive, &ctx, roots, since, 0.01, kFSEventStreamCreateFlagFileEvents |
        kFSEventStreamCreateFlagNoDefer | kFSEventStreamCreateFlagWatchRoot);
    CFRelease(roots);
    bool ok = false;
    if (stream) {
        dispatch_queue_t queue = dispatch_queue_create("coderg.replay", DISPATCH_QUEUE_SERIAL);
        FSEventStreamSetDispatchQueue(stream, queue);
        if (FSEventStreamStart(stream)) {
            int fd = open(marker, O_CREAT | O_EXCL | O_WRONLY | O_CLOEXEC, 0600);
            if (fd >= 0) {
                close(fd);
                ok = dispatch_semaphore_wait(state.history, deadline) == 0 &&
                     dispatch_semaphore_wait(state.seen, deadline) == 0;
                unlink(marker);
            }
            FSEventStreamStop(stream);
        }
        FSEventStreamInvalidate(stream);
        // No callback can retain the stack context after this function returns.
        dispatch_sync_f(queue, NULL, drained);
        FSEventStreamRelease(stream);
        dispatch_release(queue);
    }
    dispatch_release(state.history);
    dispatch_release(state.seen);
    return ok;
}
