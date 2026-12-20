# contrib/sccache

`sccache-corbet RUSTC|CC ARGS...`: the compile-cache wrapper of the fleet, set as `RUSTC_WRAPPER`, `CC` and `CXX` (and as kache's fallback). A cache outage, a
machine off the network or a closed front must cost speed, never a build: sccache 0.18 fails every compile when its storage check fails at server start, so the
wrapper runs sccache only when a server of its class already runs or the cache answers one HEAD within 3 s, and runs the compiler directly otherwise (it
remembers "down" for 60 s). A client with no credential in sight never starts a server (an anonymous server would outlive its job and starve credentialed jobs of
writes). The settings come from the environment (`SCCACHE_*`, or the profile file named in `SCCACHE_CORBET_PROFILE`), the credentials from the AWS variables or
`SCCACHE_CORBET_CRED_CMD`.

| File | Use |
|---|---|
| `sccache-corbet` | the wrapper (bash); the deployment packages it with `sccache`, `curl`, `coreutils` and `findutils` on the PATH (no coreutils `timeout` is needed) |
| `sccache-corbet.test.sh` | the behaviour against stub `sccache` and `curl`, a fake compiler and a loopback listener; needs `python3` |

The file is the wrapper exactly as the deployment ran it before it moved here; a deployment reads it as a file at a pinned revision and wraps it.

## A server that is up but never answers

A running server is not proof that it answers. sccache 0.18 serves each request in its own task; when the compiler's path does not exist in the
server's mount namespace (a server started in a sandbox or an old session, a toolchain installed later by another session), the task panics
(`server.rs:1250`, `expect("Must contain sane data, otherwise mtime is not avail")`) and the connection stays open with no reply, so the client waits for ever.
Cargo asks `rustc -vV` of every build while it holds `~/.cargo/.package-cache`, so one such probe stalled every cargo of the host.

On the hot path the wrapper therefore bounds the call: a version query (`-vV`, `-V`, `--version`, `-dumpversion`, `-dumpfullversion`, `-dumpmachine`, `-print-search-dirs`)
gets `SCCACHE_CORBET_PROBE_TIMEOUT` seconds (default 30), and any other call first asks the same of the compiler once per five minutes. With no answer the
wrapper prints one message on stderr (port, compiler, `sccache --stop-server` as the way out), runs the compiler directly and remembers the pair as blind
for one minute (`$XDG_RUNTIME_DIR/sccache-corbet-blind-*`). A compile itself has no deadline.

The deadline is kept by the shell itself (a watchdog subshell, SIGUSR1, then TERM and KILL), not by coreutils `timeout`, which the macOS build clones
do not have. The stamp files live in `$XDG_RUNTIME_DIR`, or without it in a private `${TMPDIR:-/tmp}/sccache-corbet-<uid>` created 0700; a
directory that is a symlink or not the caller's, or a private one that group or others can write, is refused, and then no stamp is kept at all.

## A sandboxed caller never starts the shared server

The shared server is one process for every caller of its port, and it outlives the job that happens to start it. `csandbox` (bwrap, `CSANDBOX_ACTIVE=1`) shows a
caller a narrowed mount namespace: `$HOME` is an empty tmpfs plus a few same-path binds, and `~/agents/scratch` holds only the caller's lane and the ccid hold list.
sccache 0.18 starts a server whenever its client finds the port closed, and the server double-forks to `systemd --user`, so the sandbox does not take it down
(no pid namespace is unshared). A server started that way sees only the sandbox's paths; the panic described above then hangs every outside caller whose compiler it
cannot see. Reproduced 2026-12-20 on a spare port with the previous wrapper: the server was left listening after the sandbox ended, parent pid 798, mount namespace
of the sandbox, `~/agents/scratch` listing only `ccidbump` and `cid`, and an outside `sccache <runner-suite rustc> -vV` slept until killed.

The wrapper therefore starts nothing when `CSANDBOX_ACTIVE=1` (what csandbox sets) or `SCCACHE_CORBET_SANDBOXED=1` (any other sandbox) is in its environment:

- a server answers on the port: it is used as for any caller. A server outside sees every path csandbox binds, because those are same-path binds of host paths;
- no server answers: the compiler runs directly, uncached, with one line on stderr (once per five minutes per port). A private server on another port is not an
  option: nothing makes it die with the sandbox. sccache stops only on a shutdown request or after `SCCACHE_IDLE_TIMEOUT` seconds with no request (600 by default,
  `0` = never), and a timer counts from the last request, not from the end of the sandbox.

`SCCACHE_START_SERVER=1` is not a switch for this: sccache sets it itself, in the environment of the server process it spawns.

Known limits: a sandboxed caller that uses a live server still fails fast (not a hang) when a path it names exists only inside the sandbox (an `--out-dir` in the tmpfs
`$HOME`, which the server outside cannot write); and a server that dies between the wrapper's connect and sccache's own would be restarted by sccache's client
inside the sandbox (a window of one connect, no more). The first needs csandbox to bind the path or the build to use a bound one; the second would need csandbox to
unshare the pid namespace.

