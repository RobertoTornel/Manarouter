# Design and review panel UI

> Simplify, then add lightness.

Use this guide when adding a view, changing a workflow, or reviewing an existing panel screen. The panel is an operator console. Start with what the operator needs to decide or do, and keep the details they need to diagnose a problem within reach.

## Plan the workflow

1. Name the task in operator terms. Identify the entry point, the information needed to act, and what the operator should see when the action finishes.
2. Read the closest existing view and the API it calls. Verify defaults, field units, permissions, and whether an operation takes effect immediately, requires a restart, or starts remote work.
3. Lay out the common path with the fewest decisions. Put optional settings under a named disclosure such as **Timeouts**. Keep required inputs, validation, and consequential choices visible.
4. Walk through loading, empty, ready, submitting, success, and failure. Include partial success or cancellation when the operation supports it.

A provider edit illustrates the distinction. Show **Configuration saved** once the edit persists. Show **Connected** only after a successful **Test connection**.

## Use the existing components

| Need | Start here |
| --- | --- |
| Navigation and page structure | The shell, skip link, and primary navigation in [index.html](../../panel/index.html) and the route handling in [app.js](../../panel/app.js) |
| Theme and layout | Shared structure in [app.css](../../panel/app.css), theme tokens in [lab.css](../../panel/lab.css), and the affected view’s stylesheet |
| Forms and server errors | `field()`, `toggle()`, `formActions()`, `applyFieldErrors()`, and `errorBlock()` in [dom.js](../../panel/dom.js) |
| Choosing an item | A native select for a short fixed list. For searchable model or account choices, use `createSearchSelect()` in [search-select.js](../../panel/search-select.js) |
| Editing and confirmation | Inline fields or a disclosure for edits in context, `contentDialog()` for a focused task, and `confirmDialog()` for consequential actions. See [dialog.js](../../panel/dialog.js) |
| Tables and feedback | `.tbl` and `.table-scroll` for comparison, `chip()` and `emptyState()` for persistent state, and [toasts](../../panel/toast.js) for brief acknowledgments |

Use type, spacing, and neutral surfaces to establish hierarchy. Reserve pink for primary actions, focus, selection, and links. Pair semantic green, amber, and red with status text such as **Healthy**, **Restart required**, or **Failed**. Use system typography for prose and monospace for exact identifiers, commands, and URLs.

Group controls by what they change. Align numeric table columns, display units near values, and give long IDs a way to wrap, expand, or be copied. Let form columns stack and action rows wrap at narrow widths. Keep horizontal scrolling inside tables that need it so navigation and form actions remain reachable.

Write labels as a verb and an object where it helps distinguish actions, such as **Save profile** or **Rotate key**. Use hints for accepted formats, units, inheritance, and consequences. Omit filler headings, decorative numbering, badges that repeat a status, and copy that restates the control. Use graphics where they explain a relationship, a trend, or a status the operator needs.

## Make each state actionable

- **Loading and empty.** Keep the view heading and layout stable. Describe what is being fetched when a wait is noticeable. Show an empty message only after a successful read, and give the operator a relevant next action.
- **Submitting and saved.** Prevent duplicate submissions while the request is pending. Keep the entered values on failure. Confirm persisted changes after the API responds, and show **Restart required** when that is what the API reports.
- **Validation and failures.** Put the problem and a practical correction near the affected input. Keep any unmapped API details in an error summary. Show a persistent error with a retry action when recovery depends on the operator.
- **Unavailable, exhausted, and unknown.** Keep these states distinct. An unreachable relay, a spent quota, and an unavailable quota measurement call for different actions. Show what the API knows and when a value was last updated if freshness matters.
- **Consequential actions.** Name the resource and describe the effect before confirmation. Keep **Save**, **Deploy**, and **Stop** distinct. For instance, saving deployment settings and starting a quota-consuming run are separate decisions.
- **Secrets.** Show saved credential fingerprints or references and use the shared reveal dialog for a newly issued client key. Keep secrets out of URLs, logs, status messages, and screenshots. Where blank keeps a saved value, say so beside the input.

## Include keyboard, touch, and zoom

- Use native buttons for actions and links for navigation. Give inputs visible, associated labels and icon-only controls accessible names. Keep the tab order consistent with the reading order.
- Keep focus visible and clear of sticky headers. Check that opening a dialog moves focus inside, Tab remains inside, and dismissing it restores focus to the opener. In a combobox, arrow keys move through choices, Enter selects, and Escape closes the list before closing an enclosing dialog.
- Make every important action reachable by keyboard and touch. Provide buttons for reordering when drag handles are present. Keep essential instructions in visible text. When a tooltip supplements a label, make it available from keyboard focus as well as hover.
- Use WCAG 2.2 AA as the review target. Check text contrast of at least **4.5:1** for ordinary text and **3:1** for large text, and **3:1** where visual boundaries or cues are needed to identify controls and their state. Aim for targets of at least **24 × 24 CSS pixels**, with more room for touch where practical. Check reflow at **320 CSS pixels**, with local scrolling for content that genuinely needs two dimensions. [WCAG 2.2](https://www.w3.org/TR/WCAG22/)
- Pair color with words or another visible cue. Announce meaningful asynchronous changes through the shared status or alert pattern, and keep repeated poll updates quiet. Respect reduced-motion preferences.

## Keep the panel light

Keep the panel install-local, with static HTML, CSS, and JavaScript. Do not leave comments in panel HTML, CSS, or JavaScript; keep names and structure clear enough to read directly. Reuse shared components and change view-specific styles at their source. Keep model math and other business rules in their existing helpers so two forms using the same inputs produce the same result.

Make conductor requests through [api.js](../../panel/api.js) using relative paths. Let it handle an expired panel session and preserve structured API errors. Build DOM with `h()` so labels and other data enter as text. Use the existing poller for periodic refresh. Preserve focus and unsaved edits when updating a view, and cancel work or ignore stale results after navigation or dialog close. [DOM helpers](../../panel/dom.js), [Poll scheduler](../../panel/poll.js)

## Review before shipping

- Start from the normal entry point and finish the task with a keyboard and a pointer.
- Try a narrow phone viewport and a desktop viewport. Check zoom, a long model ID, an empty table, and a slow or failed request. Ensure dialogs and their action rows stay reachable.
- Check that focus returns to a sensible place after closing an overlay or removing a row. Check that a refresh leaves an in-progress edit intact.
- Verify what the API received and what survives a reload. Exercise session expiry, restart, or cancellation when the changed workflow depends on it.
- Test against isolated state and fixture providers. Use Node tests for pure panel logic and the Chromium workflow for keyboard, layout, and browser behavior. Add a test where existing coverage would miss the regression. [Staging and testing](staging-and-testing.md), [When and how to add a test](writing-tests.md)
