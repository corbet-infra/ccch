# contrib/celler

The jobs that keep a Celler cache complete for signed deployment sets, and push the closures some hosts read first to a second
Celler (the mirror). The deployment (units, timers, path units, the values) lives in the deployment repository; these scripts are
the logic it runs. They are moved here as they were and are candidates for a rewrite into Rust, one script at a time, with the
test below as the contract.

| File | Use |
|---|---|
| `celler-fleet-sync.sh` | Realizes and pushes the retained roots (the stable set's targets, the sets promoted before it up to `RETAIN_SETS`, the pins) when they changed or once a day, then fails unless the cache serves every path of every closure of stable and the pins. Environment: `STATE`, `CELLER_URL`, `CELLER_NAME`, `CACHE`, `ORIGIN`, `PINS`, `RETAIN_SETS`, `CREDENTIALS_DIRECTORY` (the `push-token`). |
| `celler-fleet-mirror.sh` | Pushes the stable set's targets of `MIRROR_HOSTS` and the last publication's request (`SPOOL/request`) to the mirror through `celler-mirror-push`, then fails unless the mirror serves every path of their closures. Environment: `STATE`, `MIRROR_URL`, `MIRROR_NAME`, `MIRROR_HOSTS`, `CACHE`, `ORIGIN`, `SPOOL`, `CREDENTIALS_DIRECTORY`. |
| `celler-fleet.test.sh [SYNC MIRROR]` | The behaviour of both against stub `celler`, `celler-mirror-push`, `nix-store`, `nix` and `curl`. |

## Check

```sh
bash contrib/celler/celler-fleet.test.sh
```
