"""CPU-sized independent operator references; no model download or service."""

import unittest

import jax
import jax.numpy as jnp
import numpy as np

from ops import causal_attention, causal_depthwise_conv, gdp_recurrence


def reference_gdp(q, k, v, a, b, A_log, dt_bias, initial_state):
    # Scalar token/Householder ordering from the official GDP _step reference.
    state = np.array(initial_state, dtype=np.float32, copy=True)
    output = []

    def norm(x):
        return x / np.sqrt(np.sum(x * x, axis=-1, keepdims=True) + 1e-6)

    for t in range(len(q)):
        decay = np.exp(-np.exp(A_log) * np.logaddexp(0, a[t] + dt_bias))
        state *= decay[:, None, None]
        for j in range(k.shape[1]):
            key = norm(k[t, j])
            residual = v[t, j] - np.sum(state * key[:, None, :], axis=-1)
            beta = 1 / (1 + np.exp(-b[t, j]))
            state += (beta[:, None] * residual)[:, :, None] * key[:, None, :]
        output.append(np.sum(state * norm(q[t])[:, None, :], axis=-1) / q.shape[-1] ** 0.5)
    return np.array(output), state


class OperatorTests(unittest.TestCase):
    def test_gdp_reference_and_chunked_state(self):
        rng = np.random.default_rng(42)
        for steps in (1, 3):
            shapes = ((5, 2, 4), (5, steps, 2, 4), (5, steps, 2, 3),
                      (5, 2), (5, steps, 2), (2,), (2,), (2, 3, 4))
            args = [rng.normal(size=s).astype(np.float32) for s in shapes]
            args[0][0, 0] = 0
            args[1][1, 0, 0] = 0
            expected = reference_gdp(*args)
            actual = jax.jit(gdp_recurrence)(*args)
            for got, want in zip(actual, expected):
                np.testing.assert_allclose(got, want, atol=2e-6, rtol=2e-5)
            first, state = gdp_recurrence(*(x[:2] for x in args[:5]), *args[5:])
            rest, final = gdp_recurrence(*(x[2:] for x in args[:5]), *args[5:7], state)
            np.testing.assert_allclose(jnp.concatenate((first, rest)), actual[0], atol=2e-6)
            np.testing.assert_allclose(final, actual[1], atol=2e-6)

    def test_gdp_bfloat16_keeps_float32_state(self):
        args = [jnp.ones(s, dtype=jnp.bfloat16) for s in
                ((2, 1, 3), (2, 2, 1, 3), (2, 2, 1, 4), (2, 1),
                 (2, 2, 1), (1,), (1,), (1, 4, 3))]
        out, state = gdp_recurrence(*args)
        self.assertEqual(state.dtype, jnp.float32)
        self.assertEqual(out.dtype, jnp.float32)
        expected = reference_gdp(*(np.asarray(x, dtype=np.float32) for x in args))
        np.testing.assert_allclose(out, expected[0], atol=1e-6)
        np.testing.assert_allclose(state, expected[1], atol=1e-6)

    def test_causal_mqa_reference_and_future_isolation(self):
        rng = np.random.default_rng(7)
        q = rng.normal(size=(5, 3, 4)).astype(np.float32)
        k = rng.normal(size=(5, 1, 4)).astype(np.float32)
        v = rng.normal(size=(5, 1, 2)).astype(np.float32)
        expected = np.empty((5, 3, 2), dtype=np.float32)
        for t in range(5):
            for h in range(3):
                logits = k[:t + 1, 0] @ q[t, h] / 2
                weights = np.exp(logits - logits.max())
                expected[t, h] = weights @ v[:t + 1, 0] / weights.sum()
        actual = jax.jit(causal_attention)(q, k, v)
        np.testing.assert_allclose(actual, expected, atol=1e-6)
        k[3:] = 100
        v[3:] = -100
        np.testing.assert_allclose(causal_attention(q, k, v)[:3], actual[:3], atol=1e-6)

    def test_depthwise_kernel_orientation_padding_and_layouts(self):
        x = np.arange(1, 13, dtype=np.float32).reshape(4, 3) / 10
        weights = np.array([[1, 2, 3], [-1, 0, 2], [3, -2, 1]], dtype=np.float32)
        expected = np.zeros_like(x)
        for t in range(len(x)):
            for c in range(x.shape[1]):
                for j in range(weights.shape[1]):
                    source = t + j - weights.shape[1] + 1
                    if source >= 0:
                        expected[t, c] += x[source, c] * weights[c, j]
        expected /= 1 + np.exp(-expected)
        for weight in (weights, weights[:, None, :]):
            actual = jax.jit(causal_depthwise_conv)(x, weight)
            np.testing.assert_allclose(actual, expected, atol=1e-6)
        with self.assertRaises(ValueError):
            causal_depthwise_conv(x, np.ones((3, 2, 3)))


if __name__ == "__main__":
    unittest.main()
