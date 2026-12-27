/* What would be on the disk if the power went now.
 *
 * Preloaded into a process, this turns every fsync into a copy: of a file's
 * contents, or of a directory's list of names. Whatever was never synced is
 * not in the copy, so killing the process and rebuilding its directory from the
 * copies alone (see run.py) is what a power cut leaves behind, at its worst.
 *
 * It is stricter than most file systems. ext4 usually writes a new file's name
 * along with its contents; POSIX does not promise it, and neither does this.
 *
 * SYNCED_ROOT is the directory to watch and SYNCED_COPY where the copies go.
 */
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static atomic_long tmp_counter;

/* An inode number is used again once a file is gone, so the time the file was
 * born goes with it. */
static int identity(int dirfd, const char *name, int flags, char *out, size_t n, mode_t *mode) {
    struct statx s;
    if (statx(dirfd, name, flags | AT_SYMLINK_NOFOLLOW, STATX_INO | STATX_BTIME | STATX_MODE, &s))
        return -1;
    *mode = s.stx_mode;
    snprintf(out, n, "%llu-%lld-%u", (unsigned long long)s.stx_ino, (long long)s.stx_btime.tv_sec,
             s.stx_btime.tv_nsec);
    return 0;
}

static int copy_contents(int fd, FILE *out) {
    char path[64], buf[1 << 16];
    snprintf(path, sizeof path, "/proc/self/fd/%d", fd);
    /* Opened again: the descriptor may be for writing only. */
    int in = open(path, O_RDONLY | O_CLOEXEC);
    if (in < 0) return -1;
    ssize_t got;
    while ((got = read(in, buf, sizeof buf)) > 0) fwrite(buf, 1, got, out);
    close(in);
    return got < 0 ? -1 : 0;
}

static int copy_names(int fd, FILE *out) {
    char path[64], id[96];
    snprintf(path, sizeof path, "/proc/self/fd/%d", fd);
    DIR *d = opendir(path);
    if (!d) return -1;
    struct dirent *e;
    while ((e = readdir(d))) {
        mode_t mode;
        if (!strcmp(e->d_name, ".") || !strcmp(e->d_name, "..")) continue;
        if (identity(dirfd(d), e->d_name, 0, id, sizeof id, &mode)) continue;
        fprintf(out, "%c %s %s\n", S_ISDIR(mode) ? 'd' : 'f', id, e->d_name);
    }
    closedir(d);
    return 0;
}

static int synced(int fd) {
    const char *root = getenv("SYNCED_ROOT"), *copy = getenv("SYNCED_COPY");
    char link[64], path[4096], id[96], tmp[4096], final[4096];
    mode_t mode;
    if (!root || !copy) return 0;
    snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
    ssize_t n = readlink(link, path, sizeof path - 1);
    if (n < 0) return -1;
    path[n] = 0;
    if (strncmp(path, root, strlen(root))) return 0;
    if (identity(fd, "", AT_EMPTY_PATH, id, sizeof id, &mode)) return -1;
    snprintf(tmp, sizeof tmp, "%s/tmp-%d-%ld", copy, getpid(), atomic_fetch_add(&tmp_counter, 1));
    snprintf(final, sizeof final, "%s/%s", copy, id);
    FILE *out = fopen(tmp, "we");
    if (!out) return -1;
    int bad = S_ISDIR(mode) ? copy_names(fd, out) : copy_contents(fd, out);
    if (fclose(out) || bad) return -1;
    /* All of it or none, whenever the process dies. */
    return rename(tmp, final);
}

static int intercept(int fd) {
    int before = errno;
    if (synced(fd)) {
        perror("synced.c could not copy");
        abort();
    }
    errno = before;
    return 0;
}

int fsync(int fd) { return intercept(fd); }
int fdatasync(int fd) { return intercept(fd); }

#ifdef MAIN
/* `identity PATH` prints the name PATH's copy has. `identity --seed DIR` copies
 * everything under DIR, for a directory that is on the disk to begin with. */
#include <ftw.h>

static int seed(const char *path, const struct stat *s, int type, struct FTW *f) {
    (void)s, (void)type, (void)f;
    int fd = open(path, O_RDONLY);
    if (fd < 0) return -1;
    int bad = synced(fd);
    close(fd);
    return bad;
}

int main(int argc, char **argv) {
    char id[96];
    mode_t mode;
    if (argc == 3 && !strcmp(argv[1], "--seed")) return nftw(argv[2], seed, 32, FTW_PHYS) != 0;
    if (argc != 2 || identity(AT_FDCWD, argv[1], 0, id, sizeof id, &mode)) return 1;
    puts(id);
    return 0;
}
#endif
