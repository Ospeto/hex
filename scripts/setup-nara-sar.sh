#!/usr/bin/env bash
set -euo pipefail

if [ -n "${HEX_APPLICATION_SUPPORT_DIR:-}" ]; then
  support="$HEX_APPLICATION_SUPPORT_DIR"
elif [ "$(uname -s)" = "Darwin" ]; then
  if [ "${HEX_TEST_BUILD:-}" = "1" ]; then
    support="$HOME/Library/Application Support/hex-test"
  else
    support="$HOME/Library/Application Support/hex"
  fi
else
  data_home="${XDG_DATA_HOME:-$HOME/.local/share}"
  if [ "${HEX_TEST_BUILD:-}" = "1" ]; then
    support="$data_home/hex-test"
  else
    support="$data_home/hex"
  fi
fi

model_dir="${HEX_NARA_SAR_MODEL_DIR:-$support/models/nara-sar}"
venv_dir="$model_dir/.venv"
revision="d3c838894d9be4f4e8195a7abccaf00ebeb407ef"
base_url="https://huggingface.co/YeeNyunn/nara-sar/resolve/$revision"

sha256_verify() {
  expected="$1"
  file="$2"
  if command -v sha256sum >/dev/null 2>&1; then
    printf '%s  %s\n' "$expected" "$file" | sha256sum -c - >/dev/null 2>&1
  else
    printf '%s  %s\n' "$expected" "$file" | shasum -a 256 -c - >/dev/null 2>&1
  fi
}

download_verified() {
  rel_path="$1"
  expected_sha="$2"
  dest="$model_dir/$rel_path"
  partial="$dest.partial"

  mkdir -p "$(dirname "$dest")"
  if [ -f "$dest" ] && sha256_verify "$expected_sha" "$dest"; then
    return 0
  fi

  echo "Downloading $rel_path..."
  curl -fL --retry 3 --continue-at - "$base_url/$rel_path" -o "$partial"
  if ! sha256_verify "$expected_sha" "$partial"; then
    echo "Checksum mismatch for $rel_path" >&2
    rm -f "$partial"
    exit 1
  fi
  mv "$partial" "$dest"
}

mkdir -p "$model_dir"

download_verified "onnx/acoustic.onnx" "f16c6e4bc3274699004bef99af18bb4be08add6ec7d8b0a036fa48210cdab058"
download_verified "language.lm" "a3d35159009285b32973acbfea40ebc1dd03df71032b83119217f255d4ce3558"
download_verified "tokenizer.model" "41db3cb37ff5e55bd371b373bb3bdb3cf3daf676b3800afd4d086b611e1a0fef"
download_verified "sar.json" "2ccd3f72f3db378ec2a2749d99ed8e28e532a356d8ed0ab634c2962f75852571"
download_verified "config.json" "67e2f696db391612a3e87db548dc00174371f529dc1b73618f576363c268d6b7"
download_verified "sar_decoder.py" "34325facd721859501b32419aadb6b77f990ce4d7ef28f5ee33c7c4bb410a1b3"
download_verified "sar_syllables.py" "09c3a770b1d2f3d2adc42a8c90124dafdb6346ceb093fa8965c79b6a9b267a94"
download_verified "transcribe.py" "0ce7788cb387c91bdf9289809c5b5d691a5f26ba468ed83f4c6ddadc4d8beeb4"
download_verified "LICENSE" "cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30"
download_verified "NOTICE" "5608e30fea7207e29fdf6f5b8c9d071f74593fe8410af85df19af67597a12fb6"
download_verified "requirements.txt" "41fef69f80f8f4a61032eecbab66dccb31bcd2e21c0878b955efade2e7ec3b27"

if command -v uv >/dev/null 2>&1; then
  if [ ! -x "$venv_dir/bin/python" ]; then
    echo "Creating Python 3.11 venv with uv at $venv_dir..."
    uv venv --python 3.11 "$venv_dir"
  fi
  echo "Installing Python dependencies with uv..."
  uv pip install --python "$venv_dir/bin/python" -r "$model_dir/requirements.txt"
elif command -v python3.11 >/dev/null 2>&1; then
  if [ ! -x "$venv_dir/bin/python" ]; then
    echo "Creating Python 3.11 venv at $venv_dir..."
    python3.11 -m venv "$venv_dir"
  fi
  echo "Installing Python dependencies with pip..."
  "$venv_dir/bin/pip" install --upgrade pip
  "$venv_dir/bin/pip" install -r "$model_dir/requirements.txt"
else
  echo "Error: uv or python3.11 is required to create the Nara SAR Python environment." >&2
  echo "Install uv (https://docs.astral.sh/uv/) or Python 3.11 and re-run this script." >&2
  exit 1
fi

PYTHONPATH="$model_dir" "$venv_dir/bin/python" -c "import numpy, onnxruntime, sar_decoder, sar_syllables"
echo "Nara SAR is ready in $model_dir"
