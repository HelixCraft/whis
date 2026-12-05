> [!IMPORTANT]
> **This is a fork of [frankdierolf/whis](https://github.com/frankdierolf/whis).**
> It keeps the upstream design (CLI, desktop, mobile, providers, settings) and
> adds the changes described below. The original README follows unchanged after
> this section. A complete, commit-level list is in [FORK_CHANGES.md](FORK_CHANGES.md).

## What this fork changes

Upstream focuses on a fast record-to-clipboard loop. This fork extends that loop
so text and audio survive failures, adds a selectable local model catalog, and
makes long dictation reliable.

| Feature | What it does | Why |
|---|---|---|
| **Persistent transcription history** | Every finished transcript is written to `<data dir>/whis/entries.jsonl` and can be searched, copied, deleted, and cleared in the desktop app. The limit defaults to 500 entries and can be disabled. | The clipboard is the most fragile part of the pipeline: on Wayland `wl-copy`/arboard can fail or the selection can be replaced before you paste, and a crashed transcription used to discard the text. History is written *before* the clipboard copy, so the text always survives. |
| **Last recording storage** | The most recent recording is saved as `last_audio.wav` plus JSON metadata before transcription. It can be played, deleted, or re-transcribed with the current model. | A failed transcription, a wrong model, or a changed language setting no longer costs the recording. Re-transcription appends a new history entry and keeps the original. |
| **Local model catalog** | One catalog of 16 model entries (14 runnable: Whisper GGML, Parakeet ONNX/GGUF, Qwen3-ASR, Moonshine) drives the UI, the CLI, and the runtime. A single local provider dispatches by model path, CPU only. | Upstream had two hard-coded model families with separate download, storage, and settings paths, and linked two GGML implementations. One source of truth removes that duplication and lets new models be added without code changes. |
| **Live transcription preview** | Partial text appears under the record button after each finished chunk while the recording continues. | Long dictation gives immediate feedback that the model is producing text instead of a silent wait. |
| **Audio cleanup with metrics** | A conservative chain runs before transcription: 60 Hz high-pass, 50/60 Hz hum notches, and upward-only level normalisation. Optional denoise with modes `off`, `light` (default), `auto`, and `denoise`. | Noisy microphones hurt accuracy, but cleanup must never make a good recording worse: gain is only ever raised, a good signal is not attenuated, and the applied processing is reported (SNR, hum, gain, clipping). The stored WAV stays raw. |
| **Five denoise algorithms** | `subtraction`, `wiener`, `mmse-lsa` (default), `rnnoise`, and `deepfilter`, all driven by one continuous strength slider (0-100 %). An in-app test card records once and A/Bs any algorithm and strength on the same sample. | The original single, very gentle gate was barely audible. Selectable algorithms make the trade-off between noise reduction and speech artefacts a user choice, and the test card makes it audible before committing. |
| **Long-recording fix** | Capture uses an unbounded channel, the chunker flushes its tail, chunk cleanup runs off the audio path, a progressive transcript is only accepted when it covers the recorded duration, and a full-recording retranscription is the fallback. The stored audio is written from the recorder's own buffer. | Recordings longer than the transcription interval used to lose their end, and the stored last recording contained only one interval. |
| **Capture-stall fix** | Capture requests a 250 ms ALSA buffer and a Linux supervisor reopens the input stream if the audio callback stops. | With the short default buffer, denoising and transcribing a chunk overran the device; cpal then spun on `POLLERR` and silently stopped recording (a 130 s session captured only 114 s). |
| **Desktop UI** | History tab with search, detail, copy, delete, and clear; last-recording card; audio-quality notices; catalog-driven model picker with download progress; storage settings. | The new features need a place to live. The last-recording card sits on the History tab, and the Home tab keeps only the failed-transcription retry action. |
| **Build and release** | CPU-only build, AppImage and deb bundles, adapted release workflow, and no install prompt on first AppImage start. | The fork targets machines without a GPU and ships a self-contained Linux app. |

### Compatibility

- Existing settings are migrated automatically. Old per-engine model paths map to catalog ids, and unknown custom paths keep working.
- The CLI, desktop, and mobile crates keep their command surface. Mobile only compiles against the updated core APIs.
- History stores text and metadata, not audio. Only one last recording is kept.

---

<div align="center">
<img src="https://raw.githubusercontent.com/frankdierolf/whis/main/crates/whis-desktop/icons/128x128.png" alt="whis" width="80" height="80" />

<h3>whis</h3>
<p>
  Your voice, piped to clipboard.
  <br />
  <a href="https://whis.ink">Website</a>
  ·
  <a href="https://github.com/frankdierolf/whis/tree/main/crates/whis-desktop">Desktop</a>
  ·
  <a href="https://github.com/frankdierolf/whis/tree/main/crates/whis-mobile">Mobile</a>
  ·
  <a href="https://github.com/frankdierolf/whis/releases">Releases</a>
</p>
</div>

## Why?

- **Built for AI workflows** — speak your prompt, paste to OpenCode, Claude, Codex, ...
- **Cloud or local** — OpenAI, Mistral, Groq, Deepgram, ElevenLabs, or free with local Whisper, Parakeet, Qwen3-ASR, or Moonshine
- **Simple** — record → transcribe → clipboard

## Quick Start

```bash
# Install
cargo install whis-cli

# Setup (interactive wizard)
whis setup

# Run
whis               # Press Enter to stop — text copied!
```

## Screenshot

![whis Demo](https://raw.githubusercontent.com/frankdierolf/whis/main/demo.gif)

## Usage

```bash
# Record once
whis

# Background service mode
whis start         # Start background service
whis toggle        # Toggle recording (bind to your compositor hotkey)

# Post-process with AI (presets define the transformation)
whis --post-process

# Use with terminal AI assistants
claude "$(whis --as ai-prompt)"    # Start session with voice prompt
whis --as ai-prompt --print        # For shell mode (outputs to stdout)

# Presets
whis --as email          # Use preset
whis preset              # List all
whis preset new xyz      # Print template for new preset
whis preset edit xyz     # Edit in $EDITOR

# Transcribe existing audio
whis -f recording.wav

# Help - for you or your helper
whis --help 
```

## Installation

```bash
cargo install whis-cli
```

Or download binaries from [GitHub Releases](https://github.com/frankdierolf/whis/releases).

## Requirements

- API key from [OpenAI](https://platform.openai.com/api-keys), [Mistral](https://console.mistral.ai/api-keys), [Groq](https://console.groq.com/keys), [Deepgram](https://deepgram.com), or [ElevenLabs](https://elevenlabs.io) — or use a local model from the built-in catalog (no API key needed)
- Linux (X11/Wayland), macOS, or Windows

Local models run on the CPU, so no GPU setup is required.

**For hotkey mode** (Linux, pick one):

```bash
# Option 1: Compositor keybinding (no permissions needed)
# GNOME: Settings > Keyboard > Custom Shortcuts → whis toggle
# Sway:  bindsym Ctrl+Alt+w exec whis toggle
# Hyprland: bind = CTRL ALT, W, exec, whis toggle

# Option 2: Direct capture
sudo usermod -aG input $USER && logout
# Then: whis start
```

## Desktop & Mobile

- **[Desktop](https://github.com/frankdierolf/whis/tree/main/crates/whis-desktop)** — GUI with system tray
- **[Mobile](https://github.com/frankdierolf/whis/tree/main/crates/whis-mobile)** — Android app (Alpha)

## Development

```bash
git clone https://github.com/frankdierolf/whis.git
cd whis
just                # List all commands
just install-cli    # Build and install CLI
```

See [CONTRIBUTING.md](https://github.com/frankdierolf/whis/blob/main/CONTRIBUTING.md) for full setup instructions.

## Architecture

![Whis Architecture](https://raw.githubusercontent.com/frankdierolf/whis/main/website/public/architecture.jpg)

## License

MIT
