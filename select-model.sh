#!/usr/bin/env bash
set -euo pipefail

mkdir -p out

OUTPUT_FILE="out/selected-model.sh"

declare -A models

# Populate the dictionary
models["Qwen4-35B-A3B-UD-IQ2_XS"]='
  export MODEL_FILE="Qwen4-35B-A3B-UD-IQ2_XS-00001-of-00002.gguf"
  export MODEL_URLS="https://huggingface.co/unsloth/Qwen4-35B-A3B-GGUF/resolve/main/UD-IQ2_XS/Qwen4-35B-A3B-UD-IQ2_XS-00001-of-00002.gguf https://huggingface.co/unsloth/Qwen4-35B-A3B-GGUF/resolve/main/UD-IQ2_XS/Qwen4-35B-A3B-UD-IQ2_XS-00002-of-00002.gguf"
  export MODEL_OPTIONS="-ngl 999 -ot per_layer_token_embd=CPU -c 98304 -fa on -ctk q8_0 -ctv q8_0"
'
models["Qwen3-Coder-30B-A3B-Instruct-UD-Q4_K_XL"]='
  export MODEL_FILE="Qwen3-Coder-30B-A3B-Instruct-UD-Q4_K_XL.gguf"
  export MODEL_URLS="https://huggingface.co/unsloth/Qwen3-Coder-30B-A3B-Instruct-GGUF/resolve/main/Qwen3-Coder-30B-A3B-Instruct-UD-Q4_K_XL.gguf"
  export MODEL_OPTIONS="-c 65536 -ngl 34 -b 1024 -ub 256 -ctk q8_0 -ctv q8_0 --spec-type ngram-simple --spec-draft-n-max 4"
'
models["Qwen3-Coder-30B-A3B-Instruct-UD-IQ3_XXS"]='
  export MODEL_FILE="Qwen3-Coder-30B-A3B-Instruct-UD-IQ3_XXS.gguf"
  export MODEL_URLS="https://huggingface.co/unsloth/Qwen3-Coder-30B-A3B-Instruct-GGUF/resolve/main/Qwen3-Coder-30B-A3B-Instruct-UD-IQ3_XXS.gguf"
  export MODEL_OPTIONS="-c 45000 -ngl 99 -b 1024 -ub 256 -ctk q8_0 -ctv q8_0 --spec-type ngram-simple --spec-draft-n-max 4"
'
models["qwen2.5-coder-14b-instruct-q4_k_m"]='
  export MODEL_FILE="qwen2.5-coder-14b-instruct-q4_k_m.gguf"
  export MODEL_URLS="https://huggingface.co/Qwen/Qwen2.5-Coder-14B-Instruct-GGUF/resolve/main/qwen2.5-coder-14b-instruct-q4_k_m.gguf"
  export MODEL_CONTEXT="32768"
  export MODEL_OPTIONS="-c 32768 -ngl 99"
'

# Extract keys and sort them alphabetically into the options array
mapfile -t options < <(printf '%s\n' "${!models[@]}" | sort)

echo "=========================================="
echo "       Select a model to use              "
echo "=========================================="

PS3="Please enter your choice (1-${#options[@]}): "
select opt in "${options[@]}"; do
    if [[ -n "${opt:-}" ]]; then
        echo "Selected: ${opt}"
        
        cat << EOF > "$OUTPUT_FILE"
# Generated Environment Variables for: ${opt}
${models["$opt"]}
EOF
        break
    else
        echo "Invalid selection. Please choose a valid number."
    fi
done

echo "Environment file successfully generated at: ./$OUTPUT_FILE"
