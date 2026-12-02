# translate

Stream speech to the Parakeet + Nemotron service and translate each completed utterance into English by default. A speaker change starts a new line. Each completed utterance is flushed to stdout followed by two newline characters. Diagnostics go to stderr.

```text
-0 Hi!
-1 Hi!

-0 How is it going?
-1 I am well, thank you!
```

Speaker numbers come from the service, which assigns them independently for each utterance. The same number can refer to a different voice after a blank line. When the translation lacks speaker tags, the client aligns it to the speaker-tagged transcript using sentence boundaries or word timings. Those boundaries are approximate. `-?` marks text whose speaker could not be determined.

## Run

Set `TRANSLATE_URL` to the full URL of your combined streaming endpoint and `TRANSCRIPTION_API_KEY` to its bearer key. You can also supply the endpoint with `--url`. Once configured, start the microphone in an interactive terminal.

```sh
translate
```

This uses the system's default microphone. Press Ctrl+C to stop recording and wait for the last translation. A second Ctrl+C exits immediately. Use `--input mic` to select the microphone when stdin is redirected.

Choose a target language with `translate --target-language Spanish`. To use the same language across runs, set `TRANSLATE_TARGET_LANGUAGE`. The command-line option takes precedence. Quote names with spaces, for example `translate --target-language "Portuguese (Brazil)"`.

## Pipe audio

Piped stdin defaults to direct Opus input. This command works in a Linux shell or Windows cmd.exe.

```sh
ffmpeg -loglevel error -i recording.mp4 -map 0:a:0 -c:a libopus -f opus -page_duration 80000 -flush_packets 1 pipe:1 | translate
```

To stream a file at playback speed, add `-re` before `-i`.

An existing Ogg/Opus or WebM/Opus recording can go directly to stdin.

```sh
translate < recording.opus
translate < recording.webm
```

The client checks the container and Opus identification header before connecting, then uploads the original bytes. For WebM, the first audio track must use Opus, and its track headers must appear within the first 4 MiB. The service handles downmixing and resampling. Bare Opus packets, RTP, Vorbis, and other containers need conversion upstream. On Windows, use cmd.exe for binary pipes and the input-redirection examples above.

For raw PCM, select 16 kHz mono signed 16-bit little-endian samples explicitly. The client encodes them to Ogg/Opus as they arrive.

```sh
ffmpeg -loglevel error -i recording.mp4 -map 0:a:0 -ac 1 -ar 16000 -f s16le pipe:1 | translate --input pcm
```

EOF finalizes the session. The client continues reading events until the server completes pending translations. Utterance detection runs on the server. If Parakeet detects no utterance, the service can complete with empty output.

## Build from source

Use Rust and Cargo, CMake, and a native C/C++ toolchain. Linux also needs pkg-config and the ALSA development headers (`libasound2-dev` on Debian/Ubuntu). On Windows, use the MSVC Rust toolchain and Visual Studio C++ Build Tools with the Windows SDK. Cargo builds the bundled Opus codec. FFmpeg is only needed for the examples that invoke it.

```sh
cargo install --locked --path .
```

For a local release build, run `cargo build --release --locked`. The executable is `target/release/translate` on Linux and `target\release\translate.exe` on Windows.

On NixOS, a one-off build shell supplies the native dependencies.

```sh
nix-shell -p cargo rustc cmake pkg-config alsa-lib --run 'cargo build --release --locked'
```
