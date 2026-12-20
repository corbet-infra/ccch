# contrib/sccache

`sccache-corbet RUSTC|CC ARGS...`: the compile-cache wrapper of the fleet, set as `RUSTC_WRAPPER`, `CC` and `CXX` (and as kache's fallback). A cache outage, a
machine off the network or a closed front must cost speed, never a build: sccache 0.18 fails every compile when its storage check fails at server start, so the
wrapper runs sccache only when a server of its class already runs or the cache answers one HEAD within 3 s, and runs the compiler directly otherwise (it
remembers "down" for 60 s). A client with no credential in sight never starts a server (an anonymous server would outlive its job and starve credentialed jobs of
writes). The settings come from the environment (`SCCACHE_*`, or the profile file named in `SCCACHE_CORBET_PROFILE`), the credentials from the AWS variables or
`SCCACHE_CORBET_CRED_CMD`.

| File | Use |
|---|---|
| `sccache-corbet` | the wrapper (bash); the deployment packages it with `sccache`, `curl`, `coreutils` and `findutils` on the PATH |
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
