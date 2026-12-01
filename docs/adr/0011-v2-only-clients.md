# Speak only the bridge's V2 face of ACP

Both self-maintained clients — Mobile / Web Client (`src/`) and Desktop
Workbench (`src-gpui/`) — speak ACP V2 only, through the bridge's V2 face
(server ADR-0039), and carry no V1 fallback: `initialize` negotiates V2, and
a bridge that answers with an older protocol version gets a "bridge too old"
screen instead of a downgraded session. Turns follow the V2 model: a session
is idle once its foreground work ends, even while Background Tasks (background
shells, subagents) keep running — those are listed on the session with their
own state and stop controls. Capabilities the V1 vocabulary could not carry
are modeled on V2's own shapes (session state and background items, child
sessions, terminals, form and URL elicitation, compaction, token detail,
archive, fork cursors); only earlier history pages and tail replay cursors
stay on private bridge methods, because V2 defines no paging cursor yet.

## Considered Options

- Dual-stack clients with a V1 fallback — rejected: two protocol models in
  two codebases, for a bridge the same project ships. The bridge keeps its V1
  face, so an old client keeps working against a new bridge; the fallback
  would only matter for a new client on an old bridge, where stopping with a
  clear screen is the right answer.
- Stable V2 features only, private extensions for the rest — rejected for the
  same reason as on the server: the draft features are what carry the
  capabilities being unlocked, and both ends ship together.
- Keep the private `_meta.zcode.*` carriers for what V2 now defines —
  rejected: a standard carrier first; a private method remains only where V2
  has nothing.

## Consequences

- A client build needs a bridge at or after the V2 change-set; the "bridge
  too old" screen names that minimum.
- `session/prompt` is answered with a `messageId` as soon as the message is
  inserted — not when the work ends; loading is `session/resume`; a session's
  activity is read from its state updates rather than from a private
  turn-state notification; and a prompt sent mid-turn is inserted or held,
  never rejected as busy.
- Draft fields can change at an SDK bump; both clients are updated in the
  same change-set as the bridge. The Desktop Workbench keeps its hand-rolled
  ACP types (the `protocol` crate), so its types track the bridge's pinned
  snapshot rather than a third crate's release cadence.

## Amendment 2026-11-29: each surface by its own best form

The purpose of moving to V2 is to carry what the newest agent tools can do,
so the two clients are built for value, not for coverage, and they are not
built to match each other (user). The Parity rule in `CONTEXT.md` is not the
driver of this change-set: the desktop is not aligned with the mobile. One
capability may take a different form per surface, or exist on one surface
only — upstream itself splits them this way.

- Mobile / Web Client only: draft-completion input prediction, the grey ghost
  text that continues what the user is typing (upstream
  `docs/web-remote-control/mobile-input-prediction.md`). It is built to that
  document's triggers and thresholds.
- Desktop Workbench only: selection side chat — select a passage of the
  transcript and ask about it in a child conversation that inherits the
  parent's context, shown in the right-hand split while the parent stays
  visible (upstream `docs/ui/conversation-selection-side-chat.md`, which
  registers no entry on phones).
- Same capability, different form: background terminals live in the desktop
  terminal dock rendered by the terminal emulator and as text-tail cards on
  the phone; subagents open in the desktop's right-hand split and in a
  full-screen sheet on the phone; the queue is a drag-reorderable list on the
  desktop and a swipe-action list on the phone; token detail sits in the
  desktop status bar and in the phone's session panel.

A capability that exists on one surface only is not a gap in the other.
