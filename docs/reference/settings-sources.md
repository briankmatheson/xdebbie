# Where settings come from

Most settings live in `/etc/xdebbie/xdebbied.toml`. Three API calls save
what they set in a file of their own, and by default that file wins over
`xdebbied.toml` at every start. This page says which files, how to tell
which one a box is running on, and how to make the config file win
instead.

## The three files

| You call | It saves | Which stands in for |
|---|---|---|
| `PUT /v1/settings` | `/var/lib/xdebbie/settings.json` | `enable_discovery`, `[network] mesh_routed` |
| `PUT /v1/mesh` (`xdctl mesh ...`) | `/var/lib/xdebbie/mesh.json` | all of `[mesh]` |
| `PUT /v1/client-config` (`xdctl mesh client-config set`) | `/var/lib/xdebbie/client-config.json` | `[clients]` |

The files sit beside `state_file`. A call takes effect at once and is
kept, so a restart does not undo it.

## Which one wins: `api_overrides_configfile`

One key in `xdebbied.toml` decides, for all three files:

- `api_overrides_configfile = true` (the default): a saved file beats
  `xdebbied.toml` at every start. What you set through the API stays set.
- `api_overrides_configfile = false`: `xdebbied.toml` wins at every
  start. An API call still takes effect at once, but only until the next
  start. The call's log line says so.

Either way the box tells you when they disagree.

## How to see it

At start, xdebbied logs one line saying which saved files it found, then
one warning for every value where a saved file and `xdebbied.toml`
disagree, with both values and the one in use:

```text
INFO config sources: settings.json, mesh.json (saved by the API) override xdebbied.toml (api_overrides_configfile = true)
WARN mesh.fdb: xdebbied.toml says "derived", mesh.json (API) says "learn"; using "learn" (api_overrides_configfile = true)
```

Values that agree get no line. `journalctl -u xdebbied | grep -e 'config sources' -e 'xdebbied.toml says'`
finds them.

`xdctl config sources` shows the same, as the box found it at start:

```text
$ xdctl config sources
api_overrides_configfile = true: what the API saved beats xdebbied.toml at start

FILE                IN EFFECT  STANDS IN FOR (xdebbied.toml)            WRITTEN BY
settings.json       yes        enable_discovery, [network] mesh_routed  PUT /v1/settings
mesh.json           yes        [mesh]                                   PUT /v1/mesh
client-config.json  no file    [clients]                                PUT /v1/client-config

differs from xdebbied.toml:
  mesh.fdb: xdebbied.toml says "derived", mesh.json (API) says "learn"; using "learn"
```

`xdctl mesh ls` and `xdctl mesh client-config` end with the same note for
their own part. The API behind it is `GET /v1/config/sources`.

## Make the config file win

1. Look at what differs: `xdctl config sources`.
2. Copy anything you want to keep into `xdebbied.toml`. On a box whose
   mesh runs `fdb = "learn"` from `mesh.json`, for example, set
   `fdb = "learn"` in `[mesh]` too, or the next start goes back to
   `"derived"`.
3. Set `api_overrides_configfile = false` in `xdebbied.toml`.
4. Restart: `sudo systemctl restart xdebbied`. VMs keep running.
5. Check: `xdctl config sources` now says `no` under IN EFFECT, and the
   start logged no warnings you did not expect.

To go back, set it to `true` (or delete the line) and restart. The saved
files are still there and win again.

## Forget a saved file

- The mesh: `xdctl mesh delete` removes `mesh.json` and falls back to
  `[mesh]` at once.
- Settings or client config: delete the file and restart.

## Why it works this way

The API is how other tools (Flock, the Aviary page, `xdctl`) change a
running box, and a restart should not undo them. But twice a box ran on
values its config file did not show: timesink had discovery off for days
while its file said `enable_discovery = true` (2026-11-25), and both boxes
ran the mesh with `fdb = "learn"` while their files said `"derived"`
(2026-11-27). So the start now says every difference out loud, and you
can choose the other way round.
