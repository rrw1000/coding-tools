# Coding tools

## llama build

For NVIDIA systems:

```
cmake -B build -DGGML_CUDA=ON -DGGML_CUDA_ENABLE_UNIFIED_MEMORY=1 
cmake --build build --config Release -j8 
```
