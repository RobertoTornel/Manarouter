"""Small JAX operators for the bounded Nano inference smoke test."""

import jax
import jax.numpy as jnp


def gdp_recurrence(q, k, v, a, b, A_log, dt_bias, initial_state):
    """Run GDP over tokens, retaining the recurrent state in float32.

    q is [T,H,Dk], k/v are [T,N,H,Dk/Dv], and state is [H,Dv,Dk].
    The returned output is float32 [T,H,Dv].
    """
    q, k, v, a, b, A_log, dt_bias, state = (
        jnp.asarray(x, dtype=jnp.float32)
        for x in (q, k, v, a, b, A_log, dt_bias, initial_state)
    )

    def normalize(x):
        return x * jax.lax.rsqrt(jnp.sum(x * x, axis=-1, keepdims=True) + 1e-6)

    def token(state, inputs):
        query, keys, values, alpha, beta = inputs
        decay = jnp.exp(-jnp.exp(A_log) * jax.nn.softplus(alpha + dt_bias))
        state = state * decay[:, None, None]

        def delta(state, inputs):
            key, value, gate = inputs
            key = normalize(key)
            residual = value - jnp.einsum("hvk,hk->hv", state, key)
            state = state + (jax.nn.sigmoid(gate)[:, None] * residual)[:, :, None] * key[:, None, :]
            return state, None

        state, _ = jax.lax.scan(delta, state, (keys, values, beta))
        output = jnp.einsum("hvk,hk->hv", state, normalize(query)) / q.shape[-1] ** 0.5
        return state, output

    state, output = jax.lax.scan(token, state, (q, k, v, a, b))
    return output, state


def causal_attention(q, k, v):
    """Dense causal MQA for short contexts (within the index top-k bound).

    q is [T,H,Dk], k is [T,1,Dk], and v is [T,1,Dv].
    """
    dtype = q.dtype
    q, k, v = (jnp.asarray(x, dtype=jnp.float32) for x in (q, k, v))
    logits = jnp.einsum("thd,sd->hts", q, k[:, 0]) / q.shape[-1] ** 0.5
    positions = jnp.arange(q.shape[0])
    logits = jnp.where(positions[:, None] >= positions[None, :], logits, -jnp.inf)
    probabilities = jax.nn.softmax(logits, axis=-1)
    return jnp.einsum("hts,sv->thv", probabilities, v[:, 0]).astype(dtype)


def causal_depthwise_conv(x, weight):
    """Zero-left-padded depthwise cross-correlation followed by SiLU.

    x is [T,C]; checkpoint weights may be [C,1,K] or [C,K].
    """
    weight = jnp.asarray(weight)
    if weight.ndim == 3 and weight.shape[1] == 1:
        weight = weight[:, 0, :]
    if weight.ndim != 2 or weight.shape[0] != x.shape[1] or weight.shape[1] < 1:
        raise ValueError("convolution weight must have shape [C,K] or [C,1,K], K >= 1")
    dtype = x.dtype
    result = jax.lax.conv_general_dilated(
        jnp.asarray(x, dtype=jnp.float32)[None],
        weight.astype(jnp.float32).T[:, None, :],
        window_strides=(1,),
        padding=((weight.shape[1] - 1, 0),),
        dimension_numbers=("NWC", "WIO", "NWC"),
        feature_group_count=x.shape[1],
    )[0]
    return jax.nn.silu(result).astype(dtype)
