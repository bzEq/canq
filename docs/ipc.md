# POSIX IPC and event layer (0.14.0)

0.14.0 adds the kernel objects that X11, D-Bus and GTK expect on the local
socket and event side.

## Implemented

- **AF_UNIX sockets**: stream and datagram sockets, `socketpair`, `bind`,
  `listen`, `accept`/`accept4`, `connect`, `sendto`/`recvfrom`,
  `sendmsg`/`recvmsg`, `shutdown`, `getsockname`/`getpeername`,
  `getsockopt(SO_PEERCRED)` and filesystem names visible through
  `stat`/`unlink`.
- **SCM_RIGHTS**: ancillary descriptors are retained in a bounded in-flight
  table between `sendmsg` and `recvmsg`, including descriptors duplicated
  across the transfer.
- **poll/epoll**: `ppoll` polls every descriptor kind (pipes, sockets,
  console, evdev, eventfd, timerfd, signalfd, regular files).  Epoll is
  level-triggered and supports `EPOLL_CTL_ADD/MOD/DEL` and
  `epoll_pwait`/`epoll_pwait2`.
- **eventfd**: 64-bit counters, `EFD_SEMAPHORE`, non-blocking mode and
  poll readiness.  **timerfd**: one-shot and periodic relative/absolute
  timers.  **signalfd**: creates/updates a mask and reads pending signals as
  `signalfd_siginfo`.
- **memfd and shared tmpfs mappings**: `memfd_create`, `ftruncate`, and
  `mmap(MAP_SHARED)` over the stable tmpfs backing pages.  `/run` and
  `/dev/shm` are writable mounts; `/tmp` and `/dev/shm` have 32 x 256 KiB
  slots, `/run` has 16 x 64 KiB, and `/persist` keeps its 0.12/0.13
  compatible 1 MiB image.
- **Signals**: `SA_SIGINFO` frames include a 128-byte `siginfo_t`, and
  `SA_RESTART` re-executes an interrupted restartable syscall after the
  handler returns.
- **PI futexes**: `FUTEX_LOCK_PI`, `FUTEX_UNLOCK_PI` and
  `FUTEX_TRYLOCK_PI` use the existing turnstile priority donation and
  handoff machinery.  PI state is keyed by `(mm, uaddr)` in a fixed table;
  `recompute_priority` includes PI waiters, and task exit transfers or marks
  a PI futex `FUTEX_OWNER_DIED`.  Each PI state holds a reference to its
  owner Task and releases it on transfer, clear or state reuse, so an owner
  can exit and its Task struct can be recycled without leaving a dangling
  table entry.

## Tests

`MODE_IPC=27` in the embedded user program covers:

- stream socketpair I/O and `ppoll`;
- datagram `sendto`/`recvfrom` through a filesystem name;
- non-blocking `pipe2` and `fcntl`; 
- eventfd counter read/write;
- timerfd one-shot expiry;
- epoll readiness and data tagging;
- Unix listener/connect/accept, `SO_PEERCRED`, VFS socket `stat`/`unlink`;
- `/run` and `/dev/shm` create/write;
- `/dev/shm` and memfd `ftruncate` + shared `mmap`;
- `SCM_RIGHTS` transfer and use of the received descriptor;
- signalfd consumption;
- `SA_SIGINFO` + `SA_RESTART` through a finite `ppoll`;
- non-blocking socket reads via `fcntl`;
- low/high/medium priority PI-futex ordering, including a successful
  `TRYLOCK_PI` and a failing trylock while the lock is owned.

The kernel runs this mode on every embedded self-test boot; the external
BusyBox shell and `/sbin/init` smoke tests remain independent gates.

## Limits

- Epoll is level-triggered; `EPOLLET`, `EPOLLONESHOT` and wakeup
  remapping are not implemented.
- `FUTEX_WAIT_REQUEUE_PI`/`FUTEX_CMP_REQUEUE_PI` (PI condition variables)
  are not implemented yet.  Plain mutex PI, which is what
  `PTHREAD_PRIO_INHERIT` locks use, is supported.
- `SCM_CREDENTIALS` is not implemented; `SO_PEERCRED` is.
- Unix sockets do not appear in `getdents` listings yet, although the bound
  name is visible to `stat`, `open` is rejected, and `unlink` removes it.
- `/dev/shm` and memfd mappings are `MAP_SHARED`; `MAP_PRIVATE` mappings of
  memfd objects and a shared `fork` VMA flag remain future work.
- Socket buffers are fixed at 16 KiB per stream endpoint; datagrams are
  limited to 512 bytes and eight queued packets per endpoint.  The global
  AF_UNIX pool holds 256 endpoints and each address space has 256 fds.
  `readv` and `writev` accept up to 64 iovecs.  `recvmsg` caps one receive at
  the 16 KiB staging buffer and returns a short count for larger vectors
  instead of `EMSGSIZE`.
