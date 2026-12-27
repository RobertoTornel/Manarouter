"""Exercise the entire bounded decoder with small deterministic matrices."""

import unittest
from unittest.mock import patch

import numpy as np

from model import Nano


class Fixture:
    def __init__(self):
        self.config = {
            "layer_naming_convention": "megatron", "nope": "nope", "ffn_type": "squared_relu",
            "hybrid_layer_pattern": "M-*E", "norm_eps": 1e-5, "squared_relu_tanh_clamp_scale": 16,
            "n_heads": 1, "n_kv_heads": 1, "head_dim": 2, "v_head_dim": None, "vocab_size": 2,
            "residual": {"wide_residual": {"num_residuals": 2, "retention": {"max_forget": 0.1}}},
            "dsa": {"topk": 3},
            "gdp": {"n_v_heads": 1, "num_householder": 1, "qk_head_dim": 2, "v_head_dim": 2,
                    "decay": {"activation": "softplus", "lower_bound": None}},
            "moe": {"router_bias_space": "score", "num_experts_per_tok": 1, "routed_scale": 1},
        }
        zero = np.zeros(2, dtype=np.float32)
        zero_matrix = np.zeros((2, 2), dtype=np.float32)
        identity = np.eye(2, dtype=np.float32)
        self.tensors = {
            "tok_embeddings.weight": identity, "output.weight": identity,
            "norm.weight": np.ones(2), "wide_residual_readout.read_logit": zero,
        }
        for slot, section in [(0, "attention"), (1, "ffn"), (2, "attention"), (2, "ffn")]:
            prefix = f"layers.{slot}.{section}"
            self.tensors.update({
                prefix + "_norm.weight": np.ones(2),
                prefix + "_connection.reader.read_logit": zero,
                prefix + "_connection.writer.write_logit": zero,
                prefix + "_connection.writer.discount.retention_logit": zero,
            })
        for letter in ("q", "k", "v"):
            self.tensors[f"layers.0.attention.w{letter}.weight"] = zero_matrix
            self.tensors[f"layers.0.attention.{letter}_conv1d.weight"] = np.ones((2, 1))
            self.tensors[f"layers.2.attention.w{letter}.weight"] = identity
        for name in ("w_decay", "w_beta"):
            self.tensors[f"layers.0.attention.{name}.weight"] = np.zeros((1, 2))
        for name in ("A_log", "dt_bias"):
            self.tensors[f"layers.0.attention.decay.{name}"] = np.zeros(1)
        self.tensors.update({
            "layers.0.attention.wo_gate.weight": zero_matrix,
            "layers.0.attention.o_norm.weight": np.ones(2),
            "layers.0.attention.wo.weight": identity,
            "layers.1.ffn.ffn.w1.weight": zero_matrix,
            "layers.1.ffn.ffn.w2.weight": zero_matrix,
            "layers.2.attention.wo.weight": identity,
            "layers.2.shortcut_moe_reader.read_logit": zero,
            "layers.2.shortcut_moe_pre_norm.weight": np.ones(2),
            "layers.2.gate.weight": identity,
            "layers.2.router_biases": zero,
            "layers.2.shared_experts.w1.weight": zero_matrix,
            "layers.2.shared_experts.w2.weight": zero_matrix,
            "layers.2.routed_expert_down_proj.weight": identity,
            "layers.2.routed_expert_up_proj.weight": identity,
            "layers.2.routed_expert_norm.weight": np.ones(2),
        })
        for expert in (0, 1):
            for name in ("w1", "w2"):
                self.tensors[f"layers.2.experts.{expert}.{name}.weight"] = zero_matrix
                self.tensors[f"layers.2.experts.{expert}.{name}.weight_scale"] = np.ones(1)

    def get(self, name):
        return self.tensors[name]


class ModelTest(unittest.TestCase):
    def test_text_forward_has_expected_logits(self):
        fixture = Fixture()
        # The real packing conversion is covered by test_weights. The zero
        # expert fixture keeps the end-to-end attention result analytical.
        with patch("model.decode_mxfp4", side_effect=lambda weight, _: weight):
            logits = np.asarray(Nano(fixture).logits([0, 1]))
        eps = fixture.config["norm_eps"]
        retention = 0.95
        scale = retention ** 2 / np.sqrt(retention ** 4 / 2 + eps)
        similarity = np.exp(scale ** 2 / np.sqrt(2))
        values = scale * np.array([1, similarity]) / (1 + similarity)
        streams = retention * (retention ** 3 * np.array([0, 1]) + values)
        expected = streams / np.sqrt(np.mean(streams ** 2) + eps)
        np.testing.assert_allclose(logits, expected, rtol=2e-6, atol=2e-6)

    def test_rejects_context_beyond_top_k(self):
        with self.assertRaisesRegex(ValueError, "top-k"):
            Nano(Fixture()).logits([0, 1, 0, 1])


if __name__ == "__main__":
    unittest.main()
