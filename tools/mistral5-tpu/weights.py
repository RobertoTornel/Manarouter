"""Memory-mapped Mistral checkpoint tensors and reference quantization helpers."""
import json
from pathlib import Path
import struct

import jax.numpy as jnp
import ml_dtypes
import numpy as np

_DTYPES = {
    "BF16": ml_dtypes.bfloat16, "F32": np.float32, "F16": np.float16,
    "U8": np.uint8, "I8": np.int8, "I32": np.int32, "I64": np.int64,
    "F8_E4M3": ml_dtypes.float8_e4m3fn,
}


class Weights:
    """Read tensors lazily from indexed, local safetensors shards."""
    def __init__(self, path):
        self.path = Path(path)
        self.config = json.loads((self.path / "params.json").read_text())
        index = json.loads((self.path / "consolidated.safetensors.index.json").read_text())
        self._index = index["weight_map"]
        self._headers = {}

    def get(self, name):
        shard = self.path / self._index[name]
        if shard not in self._headers:
            with shard.open("rb") as f:
                length = struct.unpack("<Q", f.read(8))[0]
                header = json.loads(f.read(length))
            self._headers[shard] = (8 + length, header)
        base, header = self._headers[shard]
        entry = header[name]
        dtype = _DTYPES[entry["dtype"]]
        start, end = entry["data_offsets"]
        shape = tuple(entry["shape"])
        if end - start != np.prod(shape, dtype=np.int64) * np.dtype(dtype).itemsize:
            raise ValueError(f"Invalid tensor size for {name}")
        return np.memmap(shard, mode="r", dtype=dtype, offset=base + start, shape=shape)


def decode_mxfp4(packed, scales):
    """Decode low-nibble-first E2M1 blocks with E8M0 scales into float32."""
    p = jnp.asarray(packed, dtype=jnp.uint8)
    s = jnp.asarray(scales, dtype=jnp.uint8)
    if p.ndim < 1 or s.shape != p.shape[:-1] + (p.shape[-1] // 16,) or p.shape[-1] % 16:
        raise ValueError("each 32-value block requires 16 packed bytes and one scale")
    codes = jnp.stack((p & 15, p >> 4), axis=-1).reshape(p.shape[:-1] + (p.shape[-1] * 2,))
    values = jnp.array([0, .5, 1, 1.5, 2, 3, 4, 6], dtype=jnp.float32)[codes & 7]
    values = jnp.where((codes & 8) != 0, -values, values)
    factors = jnp.exp2(s.astype(jnp.float32) - 127)
    factors = jnp.where(s == 255, jnp.nan, factors)
    return values * jnp.repeat(factors, 32, axis=-1)
