/* Minimal Landlock wrapper: landlock-exec [--ro DIR]... [--rw DIR]... -- CMD...
   Handles all FS access rights of the host ABI and (ABI>=6) scopes abstract
   unix sockets and signals. Fails closed on any error. */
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
static long cr(const struct landlock_ruleset_attr *a, size_t s, __u32 f){return syscall(__NR_landlock_create_ruleset,a,s,f);}
static long ar(int fd, enum landlock_rule_type t, const void *a, __u32 f){return syscall(__NR_landlock_add_rule,fd,t,a,f);}
static long rs(int fd, __u32 f){return syscall(__NR_landlock_restrict_self,fd,f);}
#define RO (LANDLOCK_ACCESS_FS_EXECUTE|LANDLOCK_ACCESS_FS_READ_FILE|LANDLOCK_ACCESS_FS_READ_DIR)
int main(int argc,char**argv){
  int abi=cr(NULL,0,LANDLOCK_CREATE_RULESET_VERSION);
  if(abi<1){perror("landlock unavailable");return 90;}
  __u64 fs=RO|LANDLOCK_ACCESS_FS_WRITE_FILE|LANDLOCK_ACCESS_FS_REMOVE_DIR|LANDLOCK_ACCESS_FS_REMOVE_FILE|
    LANDLOCK_ACCESS_FS_MAKE_CHAR|LANDLOCK_ACCESS_FS_MAKE_DIR|LANDLOCK_ACCESS_FS_MAKE_REG|LANDLOCK_ACCESS_FS_MAKE_SOCK|
    LANDLOCK_ACCESS_FS_MAKE_FIFO|LANDLOCK_ACCESS_FS_MAKE_BLOCK|LANDLOCK_ACCESS_FS_MAKE_SYM;
  if(abi>=2) fs|=LANDLOCK_ACCESS_FS_REFER;
  if(abi>=3) fs|=LANDLOCK_ACCESS_FS_TRUNCATE;
  if(abi>=5) fs|=LANDLOCK_ACCESS_FS_IOCTL_DEV;
  struct landlock_ruleset_attr at={.handled_access_fs=fs};
  size_t sz=sizeof(__u64);
#ifdef LANDLOCK_SCOPE_SIGNAL
  if(abi>=6){at.scoped=LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET|LANDLOCK_SCOPE_SIGNAL; sz=sizeof(at);} 
#endif
  if(abi>=6) sz=sizeof(at);
  int fd=cr(&at,sz,0); if(fd<0){perror("create_ruleset");return 91;}
  int i=1;
  for(;i<argc && strcmp(argv[i],"--");i+=2){
    if(i+1>=argc){fprintf(stderr,"bad args\n");return 92;}
    __u64 acc = !strcmp(argv[i],"--rw") ? fs : RO;
    int p=open(argv[i+1],O_PATH|O_CLOEXEC); if(p<0){perror(argv[i+1]);return 93;}
    struct landlock_path_beneath_attr pb={.allowed_access=acc,.parent_fd=p};
    /* directories only accept dir rights; files get file subset */
    if(ar(fd,LANDLOCK_RULE_PATH_BENEATH,&pb,0)){
      pb.allowed_access &= (LANDLOCK_ACCESS_FS_EXECUTE|LANDLOCK_ACCESS_FS_READ_FILE|LANDLOCK_ACCESS_FS_WRITE_FILE|(abi>=3?LANDLOCK_ACCESS_FS_TRUNCATE:0)|(abi>=5?LANDLOCK_ACCESS_FS_IOCTL_DEV:0));
      if(ar(fd,LANDLOCK_RULE_PATH_BENEATH,&pb,0)){perror("add_rule");return 94;}
    }
    close(p);
  }
  if(i>=argc-1){fprintf(stderr,"no command\n");return 95;}
  if(prctl(PR_SET_NO_NEW_PRIVS,1,0,0,0)){perror("no_new_privs");return 96;}
  if(rs(fd,0)){perror("restrict_self");return 97;}
  close(fd);
  fprintf(stderr,"landlock: abi=%d enforced scoped=%s\n",abi,abi>=6?"abstract_unix,signal":"none");
  execvp(argv[i+1],argv+i+1); perror("exec"); return 98;
}
