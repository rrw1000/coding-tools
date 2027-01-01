#! /bin/sh
GLIMMER=${MODEL_PATH}/glimmer15
llama-server \
  -m ${GLIMMER}/Muse-Glimmer-1.5-30B-INT4-Q4_K.gguf \
  --mmproj ${GLIMMER}/mmproj-Muse-Glimmer-1.5-30B-INT4.gguf --image-max-tokens 4096 \
  --model-draft ${GLIMMER}/dflash-Muse-Glimmer-1.5-30B-INT4-Q4_K.gguf \
  --spec-type draft-dflash --spec-draft-n-max 15 -ngld 999 \
  -ngl 999 -fa on -ctk q4_1 --cache-type-k-swa f16 --cache-type-v-swa f16
