import json
from pathlib import Path
import tempfile
import unittest

import numpy as np
from safetensors.numpy import save_file

from weights import Weights, decode_mxfp4


class WeightTests(unittest.TestCase):
    def test_indexed_checkpoint(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp)
            tensors = {"layer.weight": np.array([[1.1, 2], [-3, 4]], np.float32),
                       "layer.qscale_weight": np.ones((2, 1), np.float32)}
            save_file(tensors, str(path / "shard.safetensors"))
            (path / "params.json").write_text(json.dumps({"dim": 2}))
            (path / "consolidated.safetensors.index.json").write_text(json.dumps({"weight_map": {k: "shard.safetensors" for k in tensors}}))
            weights = Weights(path)
            self.assertEqual(weights.config["dim"], 2)
            self.assertIsInstance(weights.get("layer.weight"), np.memmap)
            np.testing.assert_array_equal(weights.get("layer.weight"), tensors["layer.weight"])
            with self.assertRaises(KeyError):
                weights.get("missing")

    def test_mxfp4_nibbles_scales_and_invalid_shape(self):
        packed = np.array([[0x10, 0x32, 0x54, 0x76, 0x98, 0xba, 0xdc, 0xfe] * 4], np.uint8)
        result = np.asarray(decode_mxfp4(packed, np.array([[127, 128]], np.uint8)))
        expected = np.array([0, .5, 1, 1.5, 2, 3, 4, 6, 0, -.5, -1, -1.5, -2, -3, -4, -6] * 2)
        np.testing.assert_array_equal(result[0, :32], expected)
        np.testing.assert_array_equal(result[0, 32:], expected * 2)
        with self.assertRaises(ValueError):
            decode_mxfp4(packed, np.zeros((1, 1), np.uint8))


if __name__ == "__main__":
    unittest.main()
