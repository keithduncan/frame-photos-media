# Frame Photos media helper

This source builds the Linux ARM64 media helper and Vulkan bridge used by the Steam Frame viewer. The helper reads video metadata, decodes video and audio in software when needed, and drives the headset’s V4L2 hardware decoder. The Vulkan bridge imports decoded surfaces into Godot. Eligible 10-bit frames are unpacked into P010 on the same Vulkan device. The bridge reports how long its CPU waits on the Vulkan fence that protects decoder surface reuse.

Playback traces can also record wall time from the decode worker and demuxer, plus Vulkan command recording, submission and execution of the Q10C pass. The GPU measurement uses device timestamps around the conversion and its barriers. The host fence wait begins after submission returns and can overlap the GPU duration.

`frame-photos-media` has three commands. `probe` reads metadata, `transcode` processes video and audio, and `hardware` streams timestamped images from V4L2. The first two use the FFmpeg frontends and accept their corresponding arguments. For `hardware`, pass the loopback port, original byte length, track index (or `-`), seek time in seconds, packed width and height, and an optional `mono` or `stereo` layout. The default layout is `stereo`. Send the loopback bearer token on standard input. Output consists of a little-endian `f64` presentation timestamp followed by one packed NV12 frame per packet.

For live conversions, call `hardware 0 0 - POSITION WIDTH HEIGHT stereo-live` and stream the host’s fragmented MV-HEVC MP4 on standard input. The transport authenticates the host and requests a new stream starting at the requested source position for each seek. The hardware helper reads the stream sequentially and returns timestamps on the original video timeline.

The Vulkan bridge also reads sequential media from the authenticated loopback endpoint. Pass an original byte length of zero for a chunked stream. For Live Camera, the stream is packed Annex B H.264 with two views in one decoded surface. The renderer selects the appropriate half for each eye. For live Mac conversions, the bridge reads fragmented MV-HEVC MP4 and exposes the decoded eye surfaces to the renderer from the first playable fragment. Mono and stereo 10-bit HEVC share the GPU unpacker, which runs once per decoded view.

## Build on ARM64 Linux

Use Rust 1.99.1, a Linux ARM64 C toolchain with `objcopy` or `llvm-objcopy`, Bash, Make, Git, Python 3, `curl`, `patch`, `shasum`, and Godot 4.6.3. From the repository root, run the following command with the path to your Godot editor executable.

```sh
bash scripts/build-frame-decoder.sh "$PWD/Build/stage" /path/to/godot
```

The build verifies its pinned FFmpeg archive and FramePlayerX inputs, then writes the executable, shared libraries and notices under `Build/stage/hardware`. These files can be copied as a directory. The package uses one set of replaceable FFmpeg libraries. To check the helper, run `Build/stage/hardware/frame-photos-media probe -version`.

## Source and licences

The Frame Photos helper source is available under Apache 2.0. FramePlayerX sources retain their upstream licences and notices. The FFmpeg libraries and frontend sources retain their LGPL terms. The tagged release includes the FFmpeg 7.1.6 source archive. The build scripts, `fftools.mk` and `ffmpeg-7.1.6-zig-sysctl.patch` record the build options, frontend linkage and configuration change. `prepare.py` records the changes applied to the pinned FramePlayerX revision. [FramePlayerX source](https://github.com/remotesojourner/frameplayerx/tree/v0.22.0), [FFmpeg licences](https://ffmpeg.org/legal.html)

To use a modified FFmpeg build, replace the FFmpeg shared libraries in `hardware` with ABI-compatible ARM64 builds carrying the same SONAMEs. To change the frontend source or rebuild the helper itself, start with the sources and build recipe in this release. Keep the app’s media helper and Vulkan bridge from the same build.
