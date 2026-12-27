"""Pure JAX Nano feed-forward and wide-residual math.

Linear weights retain checkpoint layout ``[out_features, in_features]``.
Residual streams have shape ``[..., num_streams, hidden_size]`` and remain
FP32 in the decoder. No function allocates a model or contacts a provider.
"""

import jax
import jax.numpy as jnp


def rms_norm(x, weight, eps):
    """RMSNorm with FP32 statistics and rounding before the learned scale."""
    value = x.astype(jnp.float32)
    normalized = value * jax.lax.rsqrt(jnp.mean(value * value, axis=-1, keepdims=True) + eps)
    return normalized.astype(x.dtype) * weight


def wide_read(streams, read_logits):
    """Read sigmoid-weighted streams; coefficients do not sum to one."""
    factors = jax.nn.sigmoid(read_logits.astype(jnp.float32)).astype(streams.dtype)
    return jnp.sum(streams * factors[:, None], axis=-2)


def wide_write(streams, update, write_logits, retention_logits, max_forget):
    """Apply the diagonal retention and broadcast one sublayer update."""
    write = (2 * jax.nn.sigmoid(write_logits.astype(jnp.float32))).astype(streams.dtype)
    retention = (1 - max_forget * jax.nn.sigmoid(-retention_logits.astype(jnp.float32))).astype(streams.dtype)
    return streams * retention[:, None] + update.astype(streams.dtype)[..., None, :] * write[:, None]


def dense_ffn(x, w1, w2, clamp_scale):
    """Non-gated tanh-clamped squared-ReLU FFN, also used by each expert."""
    projected = jnp.matmul(x, jnp.swapaxes(w1, -1, -2))
    clamped = clamp_scale * jnp.tanh(projected.astype(jnp.float32) / clamp_scale)
    activation = jnp.square(jnp.maximum(clamped, 0)).astype(projected.dtype)
    return jnp.matmul(activation, jnp.swapaxes(w2, -1, -2))


def route_moe(router_x, gate, router_bias, top_k, routed_scale):
    """Return ``(weights, expert_ids)`` for Nano's score-space biased router.

    Bias affects selection only. Selected unbiased sigmoid scores are
    normalized and scaled. FP32 router projection matches the official gate.
    Equal selection scores prefer the lower expert index, as in its GPU kernel.
    ``top_k`` is a static argument when this function is compiled with JAX.
    """
    if not 0 < top_k <= gate.shape[0]:
        raise ValueError("top_k must be between one and the number of experts")
    logits = jnp.matmul(
        router_x.astype(jnp.float32), gate.astype(jnp.float32).T,
        precision=jax.lax.Precision.HIGHEST,
    )
    scores = jax.nn.sigmoid(logits)
    keys = scores if router_bias is None else scores + router_bias.astype(jnp.float32)
    _, expert_ids = jax.lax.top_k(keys, top_k)
    selected = jnp.take_along_axis(scores, expert_ids, axis=-1)
    weights = selected / jnp.sum(selected, axis=-1, keepdims=True) * routed_scale
    return weights, expert_ids
