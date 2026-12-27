"""CPU numerical checks against the official ML5 equations (no weights needed)."""

import unittest

import jax
import jax.numpy as jnp
import numpy as np

from blocks import dense_ffn, rms_norm, route_moe, wide_read, wide_write


def sigmoid(x):
    return 1 / (1 + np.exp(-x))


class BlocksTests(unittest.TestCase):
    def test_wide_residual_read_write(self):
        streams = np.arange(24, dtype=np.float32).reshape(2, 3, 4) / 7
        update = np.array([[2, -1, 0, 3], [-2, 1, 4, -3]], dtype=np.float32)
        read = np.array([-2, 0, 1], dtype=np.float32)
        write = np.array([1, -1, 0], dtype=np.float32)
        retention = np.array([-3, 2, 0], dtype=np.float32)
        expected = streams * (1 - 0.1 * sigmoid(-retention))[None, :, None]
        expected += update[:, None, :] * (2 * sigmoid(write))[None, :, None]
        actual = jax.jit(wide_write)(jnp.array(streams), jnp.array(update), jnp.array(write), jnp.array(retention), 0.1)
        np.testing.assert_allclose(actual, expected, rtol=2e-6)
        np.testing.assert_allclose(wide_read(actual, jnp.array(read)), np.sum(expected * sigmoid(read)[None, :, None], axis=1), rtol=2e-6)
        # A zero read logit gives 0.5 per stream, rather than a softmax mean.
        np.testing.assert_allclose(wide_read(jnp.ones((3, 4)), jnp.zeros(3)), np.full(4, 1.5))

    def test_rms_norm_and_bfloat16_rounding(self):
        x = jnp.array([[0, 0, 0], [-4, 2, 7]], dtype=jnp.bfloat16)
        weight = jnp.array([0.5, 2, -1], dtype=jnp.bfloat16)
        f32 = np.asarray(x, dtype=np.float32)
        normalized = f32 / np.sqrt(np.mean(f32 ** 2, axis=-1, keepdims=True) + 1e-5)
        expected = jnp.array(normalized, dtype=x.dtype) * weight
        np.testing.assert_array_equal(jax.jit(rms_norm)(x, weight, 1e-5), expected)

    def test_dense_uses_clamped_relu_squared(self):
        x = np.array([[2, -3], [-1, 4]], dtype=np.float32)
        w1 = np.array([[1, 2], [-3, 0.5], [20, 10]], dtype=np.float32)
        w2 = np.array([[1, -2, 0.5], [3, 2, -1]], dtype=np.float32)
        scale = 2.0
        expected = np.maximum(scale * np.tanh((x @ w1.T) / scale), 0) ** 2 @ w2.T
        actual = jax.jit(dense_ffn)(jnp.array(x), jnp.array(w1), jnp.array(w2), scale)
        np.testing.assert_allclose(actual, expected, atol=2e-6)

    def test_router_bias_selects_in_score_space_but_does_not_change_weights(self):
        x = np.array([[1, 0], [0, 1]], dtype=np.float32)
        gate = np.array([[5, -2], [1, 1], [0, 3], [-4, -1]], dtype=np.float32)
        bias = np.array([-0.5, 0, 0.3, 0.9], dtype=np.float32)
        scores = sigmoid(x @ gate.T)
        ids = np.argsort(-(scores + bias), axis=-1, kind="stable")[:, :2]
        selected = np.take_along_axis(scores, ids, axis=-1)
        expected = selected / selected.sum(axis=-1, keepdims=True) * 3.16
        fn = jax.jit(route_moe, static_argnames=("top_k",))
        weights, actual_ids = fn(jnp.array(x), jnp.array(gate), jnp.array(bias), 2, 3.16)
        np.testing.assert_array_equal(actual_ids, ids)
        np.testing.assert_allclose(weights, expected, rtol=2e-6)
        np.testing.assert_allclose(np.sum(weights, axis=-1), 3.16, rtol=2e-6)

    def test_router_ties_and_bounds(self):
        weights, ids = route_moe(jnp.ones((1, 2)), jnp.zeros((4, 2)), None, 2, 1.0)
        np.testing.assert_array_equal(ids, [[0, 1]])
        np.testing.assert_array_equal(weights, [[0.5, 0.5]])
        with self.assertRaises(ValueError):
            route_moe(jnp.ones((1, 2)), jnp.zeros((4, 2)), None, 5, 1.0)


if __name__ == "__main__":
    unittest.main()
