# Contributing to Siple

Thanks for helping. Siple is a source-available (FSL-1.1-ALv2) SIP softphone with a scriptable control API. Small,
focused pull requests are easiest to review. For anything large, open an issue first.

Looking for something to work on? [docs/ROADMAP.md](docs/ROADMAP.md) lists open work and known bugs;
[docs/STORE.md](docs/STORE.md) covers what is left for the app stores and Flathub.

By taking part you agree to follow the [Code of Conduct](CODE_OF_CONDUCT.md). Security problems go
through [SECURITY.md](SECURITY.md), not public issues.

## Build

Requirements: Rust 1.94+ (edition 2024), CMake and a C compiler (libopus is built from source).

| OS | Extra packages |
|---|---|
| Linux (Debian/Ubuntu) | `sudo apt install cmake pkg-config libasound2-dev build-essential` |
| macOS | Xcode command line tools, `brew install cmake` |
| Windows | Rust MSVC toolchain, Visual Studio C++ workload, CMake |

```sh
cargo build --workspace
cargo run -p siple                       # GUI
cargo run -p siple-cli -- run --headless # no window
```

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for how the crates fit together.

## Test

```sh
cargo test --workspace
```

- Unit and in-process integration tests need no PBX and no audio device.
- On Linux and Windows skip the GUI snapshot tests: `cargo test --workspace -- --skip visual_tests`.
  The reference images are rendered on macOS (Metal), so the visual tests only pass there.
- Interop tests run against a real PBX and are skipped unless `SIPLE_INTEROP=1`. See
  [Interop tests](#interop-tests). CI runs them against containerized fixtures (`interop.yml`); locally you can do the
  same with `tests/interop/run.sh`.
- `SIPLE_SIPP=1` enables the sipp edge-case scenarios in `tests/sipp/` (needs `sipp` on `PATH`, or set
  `SIPLE_SIPP_BIN` to its path).

### Interop tests

The interop tests (`crates/siple-sip/tests/interop*.rs`, `crates/siple-core/tests/{interop_*,soak}.rs`) talk to a
FreeSWITCH or Asterisk test PBX. They are skipped unless gated by an env var. CI runs them against the containerized
fixtures in `tests/interop/{freeswitch,asterisk}` (workflow `interop.yml`, one job per PBX, host networking). To do the
same on a Linux machine with docker: `tests/interop/run.sh freeswitch` (or `asterisk`); it builds the image, waits for
the PBX, writes `tests/interop/fixture.<pbx>.env` (git-ignored) and runs the tests. Docker Desktop and colima on a Mac
cannot give the PBX host networking, so use a Linux host. You can also run your own PBX:

| Variable | Meaning |
|---|---|
| `SIPLE_INTEROP=1` | enable the interop tests (run with `-- --test-threads=1`; they share PBX users) |
| `SIPLE_SOAK=1` | enable the long SRTP soak test |
| `SIPLE_INTEROP_STT=1`, `SIPLE_INTEROP_STT_CMD` | optional speech-to-text check of an IVR prompt |
| `SIPLE_INTEROP_VM=1` | also run the voicemail/MWI part (leaves a message in box 1017; about 50 s more) |
| `SIPLE_INTEROP_RTP_RANGE` | RTP port range to use, if the PBX is behind a firewall or on the same host (`20000-20999`) |
| `SIPLE_INTEROP_PBX_ENV` | absolute path of the env file to use instead of `tests/interop/pbx.env` (the fixture runs use their own) |
| `SIPLE_WIRE=1` | print the SIP trace |

The PBX details are read from `tests/interop/pbx.env` (git-ignored) or `$SIPLE_INTEROP_PBX_ENV`, one `KEY=value` per
line:

| Key | Meaning |
|---|---|
| `PBX_HOST` | bare IP of the PBX (SIP on its default ports 5060 UDP/TCP and 5061 TLS) |
| `PBX_DOMAIN` | the SIP domain (the FreeSWITCH fixture uses its IP) |
| `PBX_PASSWORD` | the password of every test user (`siple-interop` in the fixtures) |
| `PBX_ECHO_EXT`, `PBX_TONE_EXT` | echo extension (`9196`) and 1000 Hz tone extension (`9999`) |
| `PBX_KIND` | `freeswitch` (default) or `asterisk`: selects the PBX CLI commands used for the PBX-side checks |
| `PBX_SSH` | optional. `local` runs `docker exec` on this machine; any other value is an ssh target whose host runs docker. Used to read registrations and channels (and hang up on a panic). When unset the PBX-side checks are skipped with a printed note |
| `PBX_CONTAINER` | the PBX container for those checks (default `siple-fs` / `siple-asterisk`) |
| `PBX_CLI_REQUIRED` | optional. `1` makes a failing PBX CLI fail the test instead of skipping the PBX-side check (the fixtures set it) |

The tests expect users 1001 and 1003-1019 (all with `PBX_PASSWORD`), the echo (9196) and tone (9999) extensions, an IVR
that speaks within 10 s on 5000, voicemail for every user, and BLF hints for 1018 and 1019. Use the fixtures as the
reference configuration.

### Visual snapshots

GUI changes are covered by images in `crates/siple/tests/snapshots/`. When a change is meant to alter
the UI, regenerate them on macOS and commit the PNGs with the change:

```sh
UPDATE_SNAPSHOTS=1 cargo test -p siple visual
```

Look at the changed images before committing. The `*.diff.png`, `*.new.png` and `*.old.png`
scratch files are git-ignored.

## Style and checks

Run all of these before opening a PR. CI runs the same set.

```sh
# Format per package. Do NOT run `cargo fmt --all`: it reformats vendor/rsipstack.
cargo fmt -p siple-problem -p siple-media -p siple-config -p siple-core -p siple-sip -p siple -p siple-cli

cargo clippy --workspace --all-targets -- -D warnings

cargo deny check          # licenses, advisories, sources (install: cargo install cargo-deny --locked)
```

Dependencies must have an OSI-approved permissive license from the allow list in `deny.toml`
(no OpenSSL; TLS is rustls). Adding a new license or an advisory exception needs a reason in the PR.

`vendor/rsipstack` is a patched upstream copy. Every change there is marked `// siple:` and listed in
`vendor/rsipstack/SIPLE_PATCHES.md`. Prefer fixing things in `siple-sip` when you can.

## API parity rule

Siple is driven by a GUI, a JSON-RPC control API and an MCP server. **Every new feature must ship
with its JSON-RPC method, any events it needs, and the matching MCP tool in the same change.**
GUI-only behavior is not accepted.

In practice:

1. Put the behavior in the engine (`siple-core`, `siple-sip`), not in the GUI crate.
2. Register the method and its JSON schema in `crates/siple-core/src/backend.rs`
   (`backend_methods`). The MCP tools and `docs/API.md` are generated from that catalog.
3. Regenerate the API reference: `scripts/gen-api-docs.sh`. Edit prose in `docs/API-intro.md`, never the
   generated part of `docs/API.md`.
4. Document new config keys in `docs/CONFIG.md` and `crates/siple-config/config.example.toml`.
5. Add tests, including one through the control API where it makes sense.

## Commits and pull requests

- Conventional-style subjects: `feat: ...`, `fix: ...`, `docs: ...`, `ci: ...`, `refactor: ...`, `test: ...`, `chore: ...`.
- Add a line to `CHANGELOG.md` for user-visible changes.
- Branch from the default branch and keep the PR to one logical change.
- Never put real credentials, hostnames or SIP traces with passwords in issues, tests or fixtures.
  Use `example.test` names and RFC 5737 addresses (`192.0.2.0/24`).

### Contributor License Agreement

Before your first pull request can be merged, sign the [Siple Contributor License Agreement](CLA.md)
(CLA). You keep the copyright in your work; the CLA gives Signal24 LLC dba Zyno Consulting a
license to use your contribution, including under other licenses than FSL-1.1-ALv2 (for example a
commercial license, or a future change of the project license).

Signing takes one comment: the CLA bot replies on your first pull request with the exact sentence to
post. It records your signature once for all your future contributions. If you contribute on behalf
of an employer that owns your work, contact oss@zyno.io first.

Cryptographic commit signing is welcome but optional, and `Signed-off-by` lines are not required.

## Reporting bugs

Use the bug template. Include your OS, Siple version, PBX type and, for signaling problems, the SIP
trace of the failing call (`siple-cli ctl call.sip_trace` or the `logs/sip/<account>/` files) with
passwords, `Authorization` headers and SRTP `a=crypto` keys removed.
