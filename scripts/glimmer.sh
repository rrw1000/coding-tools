#! /bin/sh
llama-server -m ~/work/rrw1000/ai/Muse-Glimmer-30B-KQuant-17GB-Q4_K_M.gguf --reasoning-preserve --alias glimmer --threads 12 --flash-attn on -c 262144
