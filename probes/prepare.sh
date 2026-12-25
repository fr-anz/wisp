#!/usr/bin/env bash
# Download public benchmark inputs and build the pinned CPU-only CLI locally.
set -euo pipefail
cd "$(dirname "$0")"
mkdir -p ../target/m0
cd ../target/m0
rev=c331e9ca30b539cb5104150cabd654b6d6cd011c
if [[ ! -d whisper ]]; then
    git init -q whisper
    git -C whisper fetch --depth 1 https://github.com/ggml-org/whisper.cpp.git "$rev"
    git -C whisper checkout --detach FETCH_HEAD
fi
test "$(git -C whisper rev-parse HEAD)" = "$rev"
cmake -S whisper -B whisper/build -G Ninja -DCMAKE_BUILD_TYPE=Release \
    -DWHISPER_BUILD_TESTS=OFF -DGGML_NATIVE=OFF
cmake --build whisper/build --target whisper-cli -j 6
for model in tiny.en base.en; do
    bash whisper/models/download-ggml-model.sh "$model" "$PWD/whisper/models"
done
bash whisper/models/download-vad-model.sh silero-v6.2.0 "$PWD/whisper/models"
if [[ ! -f commands.zip ]]; then
    curl -fL https://storage.googleapis.com/download.tensorflow.org/data/mini_speech_commands.zip -o commands.zip.part
    mv commands.zip.part commands.zip
fi
sha256sum --check ../../probes/fixtures.sha256
