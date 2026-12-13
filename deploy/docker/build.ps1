param(
    [switch]$SkipBuild
)

$ErrorActionPreference = 'Stop'
$root = Resolve-Path (Join-Path $PSScriptRoot '..\..')
$stage = Join-Path $root '.docker-stage'
$cargoRegistry = Join-Path $env:USERPROFILE '.cargo\registry'
$webrtc = 'E:\bn-webrtc\extract\linux-x64-release'

if (-not (Test-Path $webrtc)) {
    throw "missing $webrtc (download webrtc-linux-x64-release.zip and extract)"
}

$packages = @(
    'main-app',
    'call-livekit-plugin',
    'comfyui-qwen-plugin',
    'asr-tts-plugin',
    'image-plugin',
    'image-gen-plugin',
    'video-plugin',
    'mcp-plugin',
    'skill-plugin',
    'time-plugin',
    'proactive-plugin',
    'memory-plugin',
    'album-plugin',
    'agent-device-plugin',
    'agent-tools-plugin'
) | ForEach-Object { "-p $_" }

if (-not $SkipBuild) {
    docker volume create bn-target | Out-Null
    New-Item -ItemType Directory -Force -Path $stage | Out-Null
    $pkgArgs = ($packages -join ' ')
    docker run --rm `
        -v "${root}:/src" `
        -v "${cargoRegistry}:/usr/local/cargo/registry" `
        -v "${webrtc}:/opt/webrtc:ro" `
        -v "E:\bn-webrtc\llvm:/opt/llvm:ro" `
        -v "bn-target:/target" `
        -v "${stage}:/out" `
        -e CARGO_TARGET_DIR=/target `
        -e CC=/opt/llvm/bin/clang `
        -e CXX=/opt/llvm/bin/clang++ `
        -e PATH=/opt/llvm/bin:/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin `
        -e LK_CUSTOM_WEBRTC=/opt/webrtc `
        -w /src `
        rust:1.98.0-bookworm `
        bash -c "sed -i 's|deb.debian.org|mirrors.tuna.tsinghua.edu.cn|g' /etc/apt/sources.list.d/debian.sources && apt-get update -qq && apt-get install -y -qq pkg-config libglib2.0-dev libssl-dev >/dev/null && cargo build --release $pkgArgs && mkdir -p /out/plugins && cp /target/release/main-app /out/ && for f in /target/release/*.so; do b=`$(basename `$f); cp `$f /out/plugins/`${b#lib}; done"
    if ($LASTEXITCODE -ne 0) { throw "build failed" }
}

docker build -f (Join-Path $PSScriptRoot 'runtime.Dockerfile') -t bn-main-app:dev $stage
