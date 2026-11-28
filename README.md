[![license](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)
[![release](https://img.shields.io/github/v/tag/Remade-With-Rust/freehold-sound)](https://github.com/Remade-With-Rust/freehold-sound/tags)
[![pure Rust](https://img.shields.io/badge/pure-Rust-b7410e.svg)](#built-for-production)
[![remade with rust](https://img.shields.io/badge/remade--with--rust-portfolio-orange.svg)](https://github.com/remade-with-rust)

### In The Wild
> [MATA Network](https://mata.network) ships Freehold Sound as part of its default creative toolkit, providing sovereign resources in a distributed cloud.

Freehold tools run locally and keep files on the user's machine: no account and no upload. Freehold Sound runs as a desktop app, and an agent can drive it over its CLI and its MCP server.

# Freehold Sound

## Sound effects, music and voice.

Freehold Sound is a multitrack audio editor for sound effects, music and voice. It is the Freehold build of SoundCraft by the ArtCraft team, in pure Rust. It saves `.free-sound` sessions and imports and converts WAV, FLAC, MP3, AAC and Ogg.

## On Remade With Rust crates

Round -5 moved Sound's Motion JPEG frame decoder and its audio crates. Audio was gated against symphonia 0.6.1 as the oracle. **The trade-off is in the table too.**

| component | replaced | gated on | result | trade-off |
|---|---|---|---|---|
| `rusty_jpeg` 0.4.14 | rusty_jpeg 0.4.7 (Motion JPEG movie frames) | 2,396 JPEGs | 0 lost, 0 panics; 52 gained (arithmetic-coded and damaged files); damaged frames open or fail as before | cut and damaged frames differ (grey fill past the cut); no real Motion JPEG movie was in the gate |
| `rusty_aac` 2.3.0, `rff` 0.9.1 | rusty_aac 2.0.1, rff 0.6.3 | 523 audio files; 10 house-encoded ADTS streams against FFmpeg 8.0.1 | 506 bit-identical; AAC within 135.4-136.7 dB of FFmpeg; an audio track after a DTS track still plays | **one damaged MP2 is now 1,152 samples shorter**: a frame whose header is damaged is dropped, so later audio arrives 26 ms earlier. Shipped as is |

## Built for production

- **Permissive licence:** MIT OR Apache-2.0.
- **Pure Rust:** the app, its CLI and every house crate in the table are written in Rust.
- **Signed releases:** every release is a signed `freehold-sound-*` tag. This one is `freehold-sound-v0.18.0-5`.
- **Built and tested:** `build-freehold -Test` on the tag's commit: 1,779 passed, 3 failed, 1 ignored. The 3 are Windows loopback timeouts that fail on untouched SoundCraft v0.18.0 and in every round since -1.
- **Binary scan:** `scan-binary` found 0 upstream names or links in either program.
- **Supply chain:** `cargo audit` on round -4: 0 vulnerabilities, 6 allowed warnings.
- **Gated before it moved:** before each crate move, the old build and the new one ran side by side on the same files. Anything the new crate lost is in the table above, with the fallback that was kept or the reason none was.

## Drive it from an agent

Every Freehold CLI has the same shape:

```sh
freehold-sound-cli commands [FILTER]            # every command, its id and its parameters
freehold-sound-cli describe <command-id>        # one command's full parameter schema
freehold-sound-cli run --in session.free-sound --cmd '<command-id>={...}'
freehold-sound-cli script steps.jsonl --in session.free-sound --save session.free-sound
freehold-sound-cli mcp                          # MCP server on stdio, headless
```

Commands are the API: the menu items are thin wrappers over the same command ids. Read `commands` first rather than guessing ids. A headless session's work is lost when the process exits unless you save.

**MCP.** `freehold-sound-cli mcp` serves Sound's commands on stdio, headless by default. Its only network use is `--connect`, a client of the running app's control port. MCP resources are `freehold-sound://`. Check `freehold-sound-cli mcp --help` for file-access roots.

## Build from a tag

Build from the latest `freehold-*` tag. Its `Cargo.toml` takes the craft-libs crates from folders beside it (the `[patch."https://github.com/storytold/craft-libs"]` section, and `[patch.crates-io]` for vendored crates): `../craft-libs` (tag `freehold-craft-libs-c5a1cbf-3`). Each is a tag of [freehold-craft-libs](https://github.com/Remade-With-Rust/freehold-craft-libs); check them out beside the tool before you build.

```sh
git clone https://github.com/Remade-With-Rust/freehold-sound
git -C freehold-sound checkout freehold-sound-v0.18.0-5
git clone https://github.com/Remade-With-Rust/freehold-craft-libs craft-libs
git -C craft-libs checkout freehold-craft-libs-c5a1cbf-3
cd freehold-sound
cargo build --release --locked
```

LICENSE-MIT, LICENSE-APACHE and NOTICE are on the tag.

## The Remade With Rust ecosystem

<!-- ORG BOILERPLATE — keep identical across repos -->

**Remade With Rust** is an initiative by **[Mata Network](https://www.mata.network/)**
to rebuild essential C and C++ tools in Rust — for the memory safety, the
predictable performance, and the freedom of a permissive license. Each project
is a reimplementation, not a fork: same wire protocols and file formats, new
code you can actually depend on.

We build the core to production grade and open-source it so the community can
extend it. No copyleft. No surprises. Just the tools we rely on, made faster and
safer.

| Project | What it is |
|---|---|
| 🎬 **[remade_ffmpeg_rs](https://github.com/Remade-With-Rust/remade_ffmpeg_rs)** | **Our FFmpeg alternative.** Drop-in `ffmpeg` and `ffprobe` binaries — demux → decode → filter → encode → mux, rebuilt as composable Rust crates with **zero GPL/LGPL**. Apache-2.0. `rusty_h264` is its H.264 codec. |
| 🧠 **[FFAI](https://github.com/Remade-With-Rust/FFAI)** | **Our sister project: media *for* AI.** "The AI media toolkit, remade with rust." Embedded ASR + TTS (**Mercury**), OCR (**Carmenta**) and vision-language captioning (**Argus**) behind an ffmpeg-style, swap-by-name architecture — no Python, no CUDA. MIT OR Apache-2.0. |
| 🌐 **[Mata Network](https://www.mata.network/)** | **The home page.** *"Stop sacrificing your privacy for convenience."* Sovereign, self-hostable privacy infrastructure — wallet & identity, password manager, contact manager, and a browser extension that stops information leaking as you browse. Remade With Rust is its open-source arm. |

→ All projects: **[github.com/Remade-With-Rust](https://github.com/Remade-With-Rust)**

<!-- /ORG BOILERPLATE -->

## License

MIT OR Apache-2.0, at your option ([LICENSE-MIT](LICENSE-MIT), [LICENSE-APACHE](LICENSE-APACHE)).

Freehold Sound is based on SoundCraft by the ArtCraft team. The ArtCraft name, wordmark and logos, which are trademarks of the ArtCraft Team, were removed from this build.

Third-party material bundled with the program is listed in [NOTICE](NOTICE), with the per-item list in ATTRIBUTION.md. The licence files are on the tag.

## About Mata Network

Freehold Sound is part of the [remade-with-rust](https://github.com/remade-with-rust)
portfolio from [Mata Network](https://www.mata.network/): the default creative
toolkit for MATA's sovereign, distributed cloud.
