import { expect, test } from "vitest";
import {
  permissionKindOf,
  permissionOptionClass,
} from "../src/chat/permissionOptions";

test("the four V2 kinds each get their own weight; anything else is neutral", () => {
  const once = permissionOptionClass("allow_once");
  const always = permissionOptionClass("allow_always");
  const rejectOnce = permissionOptionClass("reject_once");
  const rejectAlways = permissionOptionClass("reject_always");
  expect(new Set([once, always, rejectOnce, rejectAlways]).size).toBe(4);

  // "Allow once" is the only filled action.
  expect(once).toContain("bg-ink");
  for (const other of [always, rejectOnce, rejectAlways]) expect(other).not.toContain("bg-ink");

  // The pick the agent remembers is the quietest: no fill, danger text.
  expect(rejectAlways).toContain("bg-transparent");
  expect(rejectAlways).toContain("text-danger");

  // Refusing this one call is the safe turn, not a danger.
  expect(rejectOnce).not.toContain("danger");

  // An option without a kind, or with a kind of the agent's own, is neutral.
  expect(permissionOptionClass(undefined)).toBe(rejectOnce);
  expect(permissionOptionClass("allow_session")).toBe(rejectOnce);

  expect(permissionKindOf("allow_once")).toBe("allow_once");
  expect(permissionKindOf("reject_always")).toBe("reject_always");
  expect(permissionKindOf("allow")).toBeNull();
  expect(permissionKindOf(undefined)).toBeNull();
});
