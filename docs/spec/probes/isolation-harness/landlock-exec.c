/* Minimal Landlock wrapper: landlock-exec [--ro DIR]... [--rw DIR]... -- CMD...
   Requires Landlock ABI >= 6: handles every FS access right of the host ABI and
   scopes abstract unix sockets and signals. Fails closed on any error.
   Exit 90 = host unsupported (Landlock missing or ABI < 6); 91-98 = setup error. */
#define _GNU_SOURCE
#include <linux/landlock.h>
#include <sys/syscall.h>
#include <sys/prctl.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <errno.h>

#ifndef LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET
#error "kernel headers too old: need Landlock ABI 6 (LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET)"
#endif
#define MIN_ABI 6

static long cr(const struct landlock_ruleset_attr *a, size_t s, __u32 f) { return syscall(__NR_landlock_create_ruleset, a, s, f); }
static long ar(int fd, enum landlock_rule_type t, const void *a, __u32 f) { return syscall(__NR_landlock_add_rule, fd, t, a, f); }
static long rs(int fd, __u32 f) { return syscall(__NR_landlock_restrict_self, fd, f); }
#define RO (LANDLOCK_ACCESS_FS_EXECUTE | LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR)
#define FILE_RIGHTS (LANDLOCK_ACCESS_FS_EXECUTE | LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE | \
                     LANDLOCK_ACCESS_FS_TRUNCATE | LANDLOCK_ACCESS_FS_IOCTL_DEV)

int main(int argc, char **argv) {
  int abi = cr(NULL, 0, LANDLOCK_CREATE_RULESET_VERSION);
  if (abi < 0) { fprintf(stderr, "landlock: unavailable (%s)\n", strerror(errno)); return 90; }
  if (abi < MIN_ABI) { fprintf(stderr, "landlock: unavailable (abi=%d < %d, no abstract unix scoping)\n", abi, MIN_ABI); return 90; }
  __u64 fs = RO | LANDLOCK_ACCESS_FS_WRITE_FILE | LANDLOCK_ACCESS_FS_REMOVE_DIR | LANDLOCK_ACCESS_FS_REMOVE_FILE |
             LANDLOCK_ACCESS_FS_MAKE_CHAR | LANDLOCK_ACCESS_FS_MAKE_DIR | LANDLOCK_ACCESS_FS_MAKE_REG |
             LANDLOCK_ACCESS_FS_MAKE_SOCK | LANDLOCK_ACCESS_FS_MAKE_FIFO | LANDLOCK_ACCESS_FS_MAKE_BLOCK |
             LANDLOCK_ACCESS_FS_MAKE_SYM | LANDLOCK_ACCESS_FS_REFER | LANDLOCK_ACCESS_FS_TRUNCATE |
             LANDLOCK_ACCESS_FS_IOCTL_DEV;
  struct landlock_ruleset_attr at = {
    .handled_access_fs = fs,
    .scoped = LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET | LANDLOCK_SCOPE_SIGNAL,
  };
  int fd = cr(&at, sizeof(at), 0);
  if (fd < 0) { perror("create_ruleset"); return 91; }
  int i = 1;
  for (; i < argc && strcmp(argv[i], "--"); i += 2) {
    if (i + 1 >= argc || (strcmp(argv[i], "--ro") && strcmp(argv[i], "--rw"))) { fprintf(stderr, "bad args\n"); return 92; }
    __u64 acc = !strcmp(argv[i], "--rw") ? fs : RO;
    int p = open(argv[i + 1], O_PATH | O_CLOEXEC);
    if (p < 0) { perror(argv[i + 1]); return 93; }
    struct landlock_path_beneath_attr pb = { .allowed_access = acc, .parent_fd = p };
    if (ar(fd, LANDLOCK_RULE_PATH_BENEATH, &pb, 0)) {
      /* non-directories only accept file rights */
      pb.allowed_access &= FILE_RIGHTS;
      if (ar(fd, LANDLOCK_RULE_PATH_BENEATH, &pb, 0)) { perror("add_rule"); return 94; }
    }
    close(p);
  }
  if (i >= argc - 1) { fprintf(stderr, "no command\n"); return 95; }
  if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0)) { perror("no_new_privs"); return 96; }
  if (rs(fd, 0)) { perror("restrict_self"); return 97; }
  close(fd);
  fprintf(stderr, "landlock: abi=%d enforced scoped=abstract_unix,signal\n", abi);
  execvp(argv[i + 1], argv + i + 1);
  perror("exec");
  return 98;
}
