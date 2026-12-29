# Design philosophy

> Simplify, then add lightness.
> — Lotus

## Code

- Give each service one responsibility. Keep inference in the relay and administration in the conductor. Use local files for the normal configuration handoff so the two processes can restart independently.
- Move work to the stage that already has the information. Compile routing configuration when it changes, look up routes in the relay, and adapt wire formats at the provider boundary. Prefer one shared implementation for equivalent behavior and keep distinct protocol rules visible.
- Keep the work per request proportional to the decisions it makes and the bytes it handles. Reuse connections, preserve streaming and backpressure, and account for retries and in-flight work when measuring memory.
- Keep failure paths small and useful. Retain the last working routing table on a failed reload. During startup recovery, report the error and build the full runtime once the required inputs work.
- Do not write comments in code, stylesheets, or markup. If logic needs a comment to explain it, simplify or restructure the code instead. Consolidate decisions behind a single source of truth and pass the resolved flag or value rather than re-deciding the same choice across call sites.
- Use tests that enter through the normal API and reach a local fake upstream. Check ordering, limits, and error responses where paths diverge. For pure routing decisions, write a Lean model with a stated boundary and pair it with Rust tests. Verify performance changes with the same workload and CPU budget before and after.

## Visuals

Use the [panel UI design guide](guides/ui-design.md) to plan, implement, and review a workflow.

- Use the existing [panel shell](../panel/index.html) and [shared styles](../panel/app.css) as the starting point. Keep navigation, tables, forms, and status messages consistent across views.
- Give space to the things operators scan and act on: model and provider names, live status, errors, and the next available action. Keep labels short and place validation beside its field.
- Show each service's status and restart action separately. Use a pending state for a saved change that still needs a restart. Preserve visible focus, readable contrast, and a usable layout at narrow widths.
- Keep the static panel usable without a frontend build. Reuse [DOM helpers](../panel/dom.js) and render only what changed when the view can do so safely.
