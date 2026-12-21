# GPU jobs

_Simplify, then add lightness_

GPU jobs are finite tasks submitted through the relay and executed by a backend, distinct from a long-lived inference provider. The relay job API and backend adapters are in [`jobs.rs`](../crates/manarouter-relay/src/jobs.rs); CLI commands are in [`mr jobs`](../crates/mr-cli/src/jobs.rs). Kaggle's conductor lane and its account handling live in [`gpu_api.rs`](../crates/manarouter-conductor/src/gpu_api.rs).

## Part 1 — Job lifecycle

A job describes a container image, command, GPU request, resource limits and artifact output. The relay validates the request, submits it to the configured backend, records state and exposes status, logs, cancellation and artifact retrieval operations. Backend capabilities differ: inspect the job/backend API and its validation errors instead of assuming every backend supports the same GPU names or cancellation semantics.

The job view includes a maximum runtime, but that is not proof that the remote provider stops billing at that instant. Cancellation reaches the backend; if cancellation fails or the backend has already accepted work, compute may continue. Confirm terminal state and tear down provider-side resources when the backend requires it.

## Part 2 — Kaggle GPU work

Kaggle supports kernel jobs and a separate notebook-based serving lane. A queued accelerator session holds one of the account's limited batch GPU slots while queued or running. A stuck session can therefore block later submissions. The conductor supports Kaggle kernel submission/collection and a kernel deletion action; deletion calls the Kaggle CLI with the account's token isolated to the child environment. Validate the `owner/kernel-slug` reference and install the CLI where the conductor can resolve it.

The serving lane exposes a tunnel while its notebook kernel is running; it is not the same kind of stable deployment as Modal. For accounts, cold-wake behavior and platform scope, see [GPU rentals](gpu-rentals.md).

## Part 3 — Costs, credentials, and safe operation

The Modal fine-tuning reference disables Hugging Face model code by default. A deployment operator can opt in trusted repositories through `MANAROUTER_TRUSTED_MODEL_CODE`, a comma-separated list of exact repository IDs. Trusted code runs inside the worker with access to its environment.

Create platform accounts through the conductor/panel flow and keep credentials in the local vault. Job submissions and kernel execution may consume quota or incur charges. Do not submit a real job, sync live provider data, or invoke a generation workload without operator consent. Prefer local validation and mocked backend tests.

For Kaggle serving, the relay's optional cold-wake integration sends an RPC to the conductor to start the cold notebook serve before continuing the request path. It is a relay-to-conductor coordination mechanism, not the mechanism used for Modal inference: Modal endpoints wake directly through their platform serving integration. Finite job submission is a separate lane operation.

## Part 4 — Extending job support

Keep job request validation, state transitions and backend-specific behavior in the relay job module. Add the backend's capability and resource mapping, submit/poll/cancel/log/artifact handling, and clear timeout/error semantics. Add conductor lane operations only where account credentials or platform-specific cleanup are required. The CLI should remain a thin interface over the relay API.

Tests should cover validation, state transitions, backend errors, cancellation and artifact behavior without real credentials or paid work. For a platform that may leave queued sessions or remote containers behind, include an explicit cleanup path and test its failure response. See the [platform implementation guide](guides/gpu-rental-platform.md).
