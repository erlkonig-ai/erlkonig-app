/* Qualification only. Stall one regular scratch file before the real open.
 * The node receives this interposer only inside an isolated acceptance run. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <limits.h>

static void gate(const char *path) {
    const char *root = getenv("ERLKONIG_SCRATCH_OPEN_DIR");
    if (!root || !path) return;
    char source[PATH_MAX], flag[PATH_MAX], entered[PATH_MAX];
    if (snprintf(source, sizeof source, "%s/input-script", root) >= (int) sizeof source
        || strcmp(source, path) != 0) return;
    snprintf(flag, sizeof flag, "%s/hold", root);
    snprintf(entered, sizeof entered, "%s/entered", root);
    if (access(flag, F_OK) == 0) {
        int fd = creat(entered, 0600);
        if (fd >= 0) close(fd);
        while (access(flag, F_OK) == 0) usleep(10000);
    }
}

#ifdef __APPLE__
static int scratch_open(const char *path, int flags, ...) {
    int mode = 0;
    if (flags & O_CREAT) { va_list v; va_start(v, flags); mode = va_arg(v, int); va_end(v); }
    gate(path);
    return open(path, flags, mode);
}
__attribute__((used)) static const struct { const void *replacement, *original; }
interposition __attribute__((section("__DATA,__interpose"))) = { scratch_open, open };
#else
#define INTERCEPT(name) \
int name(const char *path, int flags, ...) { \
    int mode = 0; \
    if ((flags & O_CREAT) || ((flags & O_TMPFILE) == O_TMPFILE)) { \
        va_list v; va_start(v, flags); mode = va_arg(v, int); va_end(v); \
    } \
    int (*real_open)(const char *, int, ...) = dlsym(RTLD_NEXT, #name); \
    gate(path); \
    return real_open(path, flags, mode); \
}
INTERCEPT(open)
INTERCEPT(open64)
#endif
