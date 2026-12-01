// Presentation of a permission request's options. Pure, so the mapping from
// an option's meaning to its look is testable without rendering the sheet.

export type PermissionOptionKind = "allow_once" | "allow_always" | "reject_once" | "reject_always";

// Read the four V2 kinds off the wire; anything else (an agent's own value,
// an older option without one) styles as a neutral choice.
export function permissionKindOf(kind: string | undefined): PermissionOptionKind | null {
  switch (kind) {
    case "allow_once":
    case "allow_always":
    case "reject_once":
    case "reject_always":
      return kind;
    default:
      return null;
  }
}

// Visual weight follows what picking the option means. "Allow once" is the
// action; "allow always" the close second. A plain rejection is neutral —
// refusing is the safe turn, not a destructive one. "Always reject" is the
// only pick the agent remembers beyond this one call, so it is the quietest
// and the only one drawn in the danger colour.
export function permissionOptionClass(kind: string | undefined): string {
  switch (permissionKindOf(kind)) {
    case "allow_once":
      return "bg-ink text-canvas active:brightness-90";
    case "allow_always":
      return "bg-info-wash text-info ring-1 ring-inset ring-info/40 active:brightness-125";
    case "reject_always":
      return "bg-transparent text-danger ring-1 ring-inset ring-danger/25 active:brightness-125";
    default:
      return "bg-raised text-ink ring-1 ring-inset ring-hairline active:brightness-125";
  }
}
