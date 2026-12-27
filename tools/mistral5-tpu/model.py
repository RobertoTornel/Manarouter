"""Bounded text inference for the native Mistral 5 Nano checkpoint."""

import jax
import jax.numpy as jnp
import numpy as np

from blocks import dense_ffn, rms_norm, route_moe, wide_read, wide_write
from ops import causal_attention, causal_depthwise_conv, gdp_recurrence
from weights import decode_mxfp4


class Nano:
    """Reference forward with checkpoint matrices loaded and released one layer at a time."""

    def __init__(self, weights):
        self.weights = weights
        self.config = weights.config
        self.pattern = self.config["hybrid_layer_pattern"]
        self.eps = self.config["norm_eps"]
        self.residual = self.config["residual"]["wide_residual"]
        self.clamp = self.config["squared_relu_tanh_clamp_scale"]
        if (
            self.config["layer_naming_convention"] != "megatron"
            or self.config["nope"] != "nope"
            or self.config["ffn_type"] != "squared_relu"
            or self.config["moe"]["router_bias_space"] != "score"
            or self.config["gdp"]["decay"] != {"activation": "softplus", "lower_bound": None}
        ):
            raise ValueError("Unsupported Nano configuration")

    def get(self, name):
        return jnp.asarray(self.weights.get(name))

    def projection(self, x, name):
        # The checkpoint's dense matrices are BF16 values. This reference
        # evaluates them directly, without vLLM's additional MXFP8 rounding.
        return x.astype(jnp.float32) @ self.get(name + ".weight").astype(jnp.float32).T

    def read(self, streams, prefix, connection, norm):
        readout = wide_read(streams, self.get(prefix + connection))
        weight = self.get(prefix + norm)
        return rms_norm(readout.astype(weight.dtype), weight, self.eps)

    def write(self, streams, update, connection):
        return wide_write(
            streams,
            update,
            self.get(connection + ".writer.write_logit"),
            self.get(connection + ".writer.discount.retention_logit"),
            self.residual["retention"]["max_forget"],
        )

    def gdp(self, x, prefix):
        gdp = self.config["gdp"]
        token_count = x.shape[0]
        heads = gdp["n_v_heads"]
        updates = gdp["num_householder"]
        key_dim = gdp["qk_head_dim"]
        value_dim = gdp["v_head_dim"]

        def convolved(letter):
            projected = self.projection(x, prefix + "w" + letter)
            return causal_depthwise_conv(projected, self.get(prefix + letter + "_conv1d.weight"))

        q = convolved("q").reshape(token_count, heads, key_dim)
        k = convolved("k").reshape(token_count, heads, updates, key_dim).swapaxes(1, 2)
        v = convolved("v").reshape(token_count, heads, updates, value_dim).swapaxes(1, 2)
        decay = self.projection(x, prefix + "w_decay")
        beta = self.projection(x, prefix + "w_beta").reshape(token_count, heads, updates)
        initial = jnp.zeros((heads, value_dim, key_dim), dtype=jnp.float32)
        values, _ = gdp_recurrence(
            q, k, v, decay, beta.swapaxes(1, 2),
            self.get(prefix + "decay.A_log"), self.get(prefix + "decay.dt_bias"), initial,
        )
        gate = self.projection(x, prefix + "wo_gate").reshape(values.shape)
        weight = self.get(prefix + "o_norm.weight").reshape(heads, value_dim)
        output = rms_norm(values * jax.nn.silu(gate), weight, self.eps)
        return self.projection(output.reshape(token_count, -1), prefix + "wo")

    def attention(self, x, prefix):
        count = x.shape[0]
        head_dim = self.config["head_dim"]
        value_dim = self.config["v_head_dim"] or head_dim
        q = self.projection(x, prefix + "wq").reshape(count, self.config["n_heads"], head_dim)
        k = self.projection(x, prefix + "wk").reshape(count, 1, head_dim)
        v = self.projection(x, prefix + "wv").reshape(count, 1, value_dim)
        # When the sequence fits inside the indexer's top-k, all causal keys
        # are available. Longer sequences require the learned sparse indexer.
        return self.projection(causal_attention(q, k, v).reshape(count, -1), prefix + "wo")

    def dense(self, x, prefix):
        return dense_ffn(x, self.get(prefix + ".w1.weight"), self.get(prefix + ".w2.weight"), self.clamp)

    def routed(self, shortcut, prefix):
        moe = self.config["moe"]
        probabilities, indices = route_moe(
            shortcut, self.get(prefix + "gate.weight"), self.get(prefix + "router_biases"),
            moe["num_experts_per_tok"], moe["routed_scale"],
        )
        latent = self.projection(shortcut, prefix + "routed_expert_down_proj")
        combined = jnp.zeros_like(latent)
        selected = np.asarray(indices)
        for expert in np.unique(selected):
            token_rows, route_columns = np.where(selected == expert)
            stem = prefix + f"experts.{expert}."
            w1, w2 = (
                decode_mxfp4(self.get(stem + key + ".weight"), self.get(stem + key + ".weight_scale"))
                for key in ("w1", "w2")
            )
            output = dense_ffn(latent[token_rows], w1, w2, self.clamp)
            combined = combined.at[token_rows].add(output * probabilities[token_rows, route_columns, None])
            combined.block_until_ready()
        normalized = rms_norm(combined, self.get(prefix + "routed_expert_norm.weight"), self.eps)
        return self.projection(normalized, prefix + "routed_expert_up_proj")

    def logits(self, token_ids):
        """Return full next-token logits for a single short text sequence."""
        ids = np.asarray(token_ids)
        if ids.ndim != 1 or not 1 <= ids.size <= self.config["dsa"]["topk"]:
            raise ValueError("Token count must fit inside the Nano sparse-attention top-k")
        if not np.issubdtype(ids.dtype, np.integer) or np.any(ids < 0) or np.any(ids >= self.config["vocab_size"]):
            raise ValueError("Invalid token IDs")
        # Slice the host embedding table before sending it to the accelerator.
        embedding = jnp.asarray(self.weights.get("tok_embeddings.weight")[ids])
        streams = jnp.repeat(embedding[:, None, :], self.residual["num_residuals"], axis=1).astype(jnp.float32)
        for slot, mixer in enumerate(self.pattern):
            if mixer in "-E":
                continue
            if mixer not in "M*":
                raise ValueError(f"Unknown mixer {mixer!r}")
            prefix = f"layers.{slot}."
            ffn = self.pattern[slot + 1:slot + 2]
            # Nano stores MoE weights with the preceding mixer and dense FFN
            # weights at the separate dense sublayer's checkpoint index.
            shortcut = None
            if ffn == "E":
                shortcut = self.read(streams, prefix, "shortcut_moe_reader.read_logit", "shortcut_moe_pre_norm.weight")
            x = self.read(streams, prefix, "attention_connection.reader.read_logit", "attention_norm.weight")
            attention = self.gdp if mixer == "M" else self.attention
            streams = self.write(streams, attention(x, prefix + "attention."), prefix + "attention_connection")
            if ffn in ("-", "E"):
                ffn_prefix = f"layers.{slot + 1}." if ffn == "-" else prefix
                x = self.read(streams, ffn_prefix, "ffn_connection.reader.read_logit", "ffn_norm.weight")
                if shortcut is None:
                    update = self.dense(x, ffn_prefix + "ffn.ffn")
                else:
                    update = self.dense(x, ffn_prefix + "shared_experts") + self.routed(shortcut, ffn_prefix)
                streams = self.write(streams, update, ffn_prefix + "ffn_connection")
            streams.block_until_ready()
        output = self.read(streams[-1], "", "wide_residual_readout.read_logit", "norm.weight")
        return self.projection(output, "output")
