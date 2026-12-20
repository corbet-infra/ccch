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
