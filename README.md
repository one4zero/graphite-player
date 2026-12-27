# Graphite Player

**A very fast audio player for Windows, written in Rust.** Double-click a sound and it is already playing.

*[Описание на русском](README.ru.md)*

![Graphite Player: compact bar, playlist and favorites](assets/screenshot.png)

## How fast

Time from opening a file to actual sound, compared with the Media Player that ships with Windows 11:

| | Graphite Player | Windows Media Player | Difference |
|---|---:|---:|---:|
| Already running | **55 ms** | 1423 ms | 26× faster |
| Cold start | **146 ms** | 2406 ms | 16× faster |
| Private memory | **11 MB** | 92 MB | 8× less |
| Size on disk | **2.9 MB** | 36 MB | 12× less |

<details>
<summary>How this was measured</summary>

- Both players open the same MP3 files through the same call a double-click uses (`ShellExecuteEx`).
- The clock stops when the player's Windows audio session reports a non-zero level, so neither player reports on itself.
- Median of 12 runs per row, after one warm-up run. Ranges: 43–103 ms and 1277–1567 ms when running; 120–181 ms and 2141–2967 ms cold. "Cold" means the process was killed first; files were already in the disk cache.
- Graphite normally stays in the tray, so "already running" is its everyday case. The Windows player exits when you close it, so its everyday case is the cold one.
- Core i5-13400F, 32 GB RAM, Windows 11, Media Player 11.2610.16.0. The PC was in normal use, with some background load during the runs. Your numbers will differ.

Reproduce it with [`examples/bench.rs`](examples/bench.rs).

</details>

### Why

- Sound comes first: the audio device and the file open in parallel, before the window exists.
- Playback starts after 40 ms of audio is decoded. The rest streams.
- Explorer hands files to the running player over COM, so no new process is started.
- The window is plain Win32 and Direct2D, drawn on the CPU. There is no web view, UI framework or GPU start-up.

## Features

- MP3, WAV, FLAC, M4A (AAC, ALAC) and OGG (Vorbis, Opus)
- Compact bar for a single sound, which unfolds into a playlist
- Steps through the other sounds in the same folder automatically
- Favorites collected from anywhere on the PC
- Shuffle, repeat all, repeat one
- Speed from 0.5× to 2× without changing pitch
- Media keys and the Windows media panel, even when minimized
- Right-click: show in folder, copy the file, add to favorites, move the file to the Recycle Bin
- Drag and drop, always on top, per-monitor scaling, follows the default audio device

The interface is in Russian.

| Key | Action |
|---|---|
| Space | Play / pause |
| ← → | Seek |
| ↑ ↓ or Ctrl+← → | Previous / next |
| S, R, M, F | Shuffle, repeat, mute, favorite |
| Ctrl+O, Ctrl+C | Open files, copy the current file |
| Esc | Stop and hide to the tray |

## Build and install

You need Windows 10 or 11 (icons use a font that ships with Windows 11), [Rust](https://rustup.rs), the Visual Studio C++ build tools and CMake (for libopus).

```
cargo build --release
target\release\player.exe --install
```

`--install` copies the player to your user profile and needs no administrator rights. Then right-click the tray icon and choose «Сделать плеером по умолчанию» to make it the default; Windows only lets the user do that. `--uninstall` removes it.

Tests need ffmpeg to generate sample files:

```
sh tests/make-fixtures.sh
cargo test
```

## Built with

[Symphonia](https://github.com/pdeljanov/Symphonia) and libopus for decoding, [windows-rs](https://github.com/microsoft/windows-rs) for everything else.
