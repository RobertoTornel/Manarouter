# API manual

## Part III — client contracts, then add lightness

> **Simplify, then add lightness.**

The relay listens at `http://127.0.0.1:20900` by default. OpenAI-compatible clients use `http://127.0.0.1:20900/v1`; Anthropic Messages clients use the root `http://127.0.0.1:20900`. Send a **client key**, not an upstream provider credential, as `Authorization: Bearer <client-key>` or `x-api-key: <client-key>`. Keys can be limited by model, route, combo, request count, and token budget. Missing or invalid keys receive `401`; an authenticated key outside its scopes receives `403`. On deliberate open/keyless mode, an absent credential may pass, but any presented key is still checked and rejected if invalid or unverifiable. See [authentication](../crates/manarouter-relay/src/server.rs#L7650), [key extraction](../crates/manarouter-relay/src/server.rs#L10390), and the [route table](../crates/manarouter-relay/src/server.rs#L194).

Example (substitute a configured `provider/model` or combo and keep a real client key out of chat and shell history):

```bash
curl http://127.0.0.1:20900/v1/chat/completions \
  -H 'Authorization: Bearer YOUR_CLIENT_KEY' \
  -H 'Content-Type: application/json' \
  -d '{"model":"PROVIDER/MODEL","messages":[{"role":"user","content":"Hello"}]}'
```

## OpenAI-compatible and Anthropic forwarded surfaces

The route table currently mounts these request families:

| Surface | Routes |
|---|---|
| Chat, Responses, embeddings | `POST /v1/chat/completions`, `POST /v1/responses`, `POST /v1/embeddings` |
| Audio | `/v1/audio/transcriptions`, `/v1/audio/translations`, `/v1/audio/speech`, `GET /v1/audio/voices` |
| Images, moderation, OCR | `/v1/images/generations`, `/v1/images/edits`, `/v1/images/variations`, `/v1/moderations`, `/v1/ocr` |
| Video | `/v1/videos` create and `/v1/videos/{id}` plus `/v1/videos/{id}/content` reads |
| Realtime session setup | `POST /v1/realtime/client_secrets`, `POST /v1/realtime/calls`, `GET /v1/realtime` WebSocket |
| Fine-tuning and containers | `/v1/fine_tuning/jobs` and subpaths; `/v1/containers` and subpaths |
| Anthropic Messages | `/v1/messages`, `/v1/messages/count_tokens` |
| Models | `GET /v1/models`, `GET /v1/models/{provider}/{model}`, `DELETE /v1/models/{provider}/{model}` |

A realtime WebSocket connection counts as one request. Keys with token caps cannot open these sockets until the relay can account for usage across individual turns.

The generic forwarding routes preserve method, path/query, and request body as appropriate for the client surface, then translate to the declared upstream dialect. Model-bearing routes require a model in the body except the three routes that intentionally resolve by capability when the model is omitted: moderation, image edits, and image variations. Provider capability configuration is still required. `/v1/models` lists the compiled snapshot, not a live upstream catalog. Model deletion is refused; it does not delete a provider model. `GET /healthz` and `/api/hello` are unauthenticated liveness routes and do not probe provider health. Route definitions are in [server.rs](../crates/manarouter-relay/src/server.rs#L194); model listing behavior is in [list_models](../crates/manarouter-relay/src/server.rs#L850).

Streaming follows the selected upstream/client dialect. A streaming response is passed through as events where the dialect permits; response storage skips event streams. For hedged streams, if a committed participant dies mid-body, the relay may silently switch before bytes reach the client, or emit a `manarouter.retry` boundary when restart is permitted. It refuses to splice after a tool-call delta. See [recovery behavior](../crates/manarouter-relay/src/recovery.rs#L1) and [Responses storage](../crates/manarouter-relay/src/responses.rs#L120).

The interactive dispatch body is limited to 32 MiB. Oversized requests receive `413`; unreadable bodies receive `400`. Multipart bodies are scanned for a `model` form field but forwarded byte-for-byte. The relay may adapt fields or roles when translating to a provider dialect, so raw wire identity is only promised for the unchanged multipart payload case. See [body limit and read path](../crates/manarouter-relay/src/server.rs#L64) and [dispatch body/model scan](../crates/manarouter-relay/src/server.rs#L3017).

## Local persisted APIs

These APIs are implemented by the relay and persist under its configured state directory. They are authenticated local services; they do not imply that a provider supports the corresponding remote feature. Resource IDs are validated before they are joined to filesystem paths. Their API shapes are intentionally bounded and should not be read as complete implementations of every vendor behavior.

Stored objects belong to the relay instance. The caller's key controls access to the API but does not partition its files, jobs, or other stored objects. Use separate instances and state directories for callers who need separate data.

### Files and batches

- `POST/GET /v1/files`, `GET/DELETE /v1/files/{id}`, `GET /v1/files/{id}/content`
- `POST/GET /v1/batches`, `GET /v1/batches/{id}`, `POST /v1/batches/{id}/cancel`

Files are capped at 32 MiB; batch input supports at most 50,000 items and each item body is capped at 16 MiB. A fixed worker pool defaults to four workers and can be set with `MANAROUTER_BATCH_WORKERS` (accepted range 1–64). Items run through the relay's normal route/translation path but are not streamed. Settled item records are written incrementally so completed work can be recovered after restart; in-flight work may be repeated after a crash. `completion_window` is recorded but does not expire work. Client-key metering counts the submitted batch as one submission, not one call per item. A `max_cost_usd` ceiling only stops future dispatch after settled costs reach it and may overshoot for an already-running item; unpriced endpoints make the report a floor. See [batch limits and recovery](../crates/manarouter-relay/src/batch.rs#L150), [batch routes](../crates/manarouter-relay/src/server.rs#L235), and [worker configuration](../crates/manarouter-relay/src/batch.rs#L192).

### Stored Responses

`POST /v1/responses` with `store: true` stores a successful, non-streaming JSON response that has a safe ID and fits the 8 MiB store cap. Retrieval and management routes are `GET/DELETE /v1/responses/{id}`, `POST /v1/responses/{id}/cancel`, and `GET /v1/responses/{id}/input_items`. These operate on locally recorded responses; cancellation does not cancel an already-running upstream generation. See [response routes and storage eligibility](../crates/manarouter-relay/src/responses.rs#L64).

### Upload sessions

`POST /v1/uploads`, `POST /v1/uploads/{id}/parts`, `POST /v1/uploads/{id}/complete`, and `POST /v1/uploads/{id}/cancel` provide resumable local upload assembly. One completed file is limited to 32 MiB, each JSON control body to 1 MiB, and the multipart/request envelope allows 64 KiB overhead beyond file data. Completion validates the selected part set before assembly. This is a local upload lane; it is not a general remote provider file API. See [upload limits and routes](../crates/manarouter-relay/src/uploads.rs#L100).

### Vector stores and search

Routes include `GET/POST /v1/vector_stores`, `GET/POST/DELETE /v1/vector_stores/{id}`, file listing/attachment/removal under `/files`, file batches under `/file_batches`, `POST /v1/vector_stores/{id}/search`, and cross-store `POST /v1/search`. The relay stores chunks locally and uses a configured embedding model through the normal relay path; this is not hosted provider vector storage. Per-request JSON is limited to 1 MiB; search returns at most 50 results and merged search accepts at most 100 stores. Attachment is capped at 200,000 chunks and 100 MiB of chunk text. See [vector-store routes and limits](../crates/manarouter-relay/src/vector_stores.rs#L70).

### Evals

`POST /v1/evals`, `GET /v1/evals/{id}`, `POST /v1/evals/{id}/runs`, and `GET /v1/evals/{id}/runs/{run_id}` create and run local evaluations. Runs are synchronous and can issue one model call per item plus calls for `label_model` grading criteria. Implemented criteria are `string_check` (`eq`, `ne`, `like`, `ilike`) and `label_model`; unsupported criterion types are stored in definitions but refused when a run attempts to execute them. Each response read is capped at 8 MiB. See [eval route contract](../crates/manarouter-relay/src/evals.rs#L1).

### GPU jobs

`POST/GET /v1/jobs`, `GET /v1/jobs/{id}`, `POST /v1/jobs/{id}/cancel`, and `GET /v1/jobs/{id}/artifacts/{name}` form the separate container-job lane. Implemented backends are `demo` (local simulator) and `vast` (Vast.ai API integration requiring `VAST_API_KEY`). A job body is limited to 1 MiB, an artifact to 64 MiB, and `max_seconds` to six hours. The `vast` integration is code-present but has not been verified against a live rental here; job acceptance is not evidence that a GPU completed the task. Environment variable values are not returned by the job view. See [job backends and limits](../crates/manarouter-relay/src/jobs.rs#L1) and [job routes](../crates/manarouter-relay/src/server.rs#L253).

## Control-only endpoints and unsupported assumptions

`POST /control/probe` runs a real request and may consume provider quota. `GET /control/activity` reads recent route activity. `POST /control/rental-death` records a platform cooldown. All three require loopback access and the internal token the relay provisions under the shared state directory. Keep these endpoints private and get operator consent before a live probe. The optional Kaggle wake RPC belongs to the conductor. The complete route table lists mounted paths, including routes that require a declared provider capability. See [control handlers](../crates/manarouter-relay/src/server.rs#L400) and [capability gate](../crates/manarouter-relay/src/server.rs#L3219).
