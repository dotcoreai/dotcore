import { describe, expect, it } from "vitest";

import { fieldError } from "@/lib/field-message";
import { focusFirstInvalidField, toFieldErrors } from "@/lib/form-validation";

describe("form validation", () => {
  it("preserves declared field order while omitting valid fields", () => {
    const errors = toFieldErrors([
      ["route-name", fieldError("Required", "Enter a route name before saving.")],
      ["deployment", undefined],
      ["fallback-group", fieldError("Required", "Choose a deployment before saving.")],
    ]);

    expect([...errors]).toEqual([
      ["route-name", fieldError("Required", "Enter a route name before saving.")],
      ["fallback-group", fieldError("Required", "Choose a deployment before saving.")],
    ]);
  });

  it("focuses the first registered invalid field without focusing later errors", () => {
    const routeName = document.createElement("input");
    const deployment = document.createElement("input");
    document.body.append(routeName, deployment);

    try {
      const errors = toFieldErrors([
        ["route-name", fieldError("Required", "Enter a route name before saving.")],
        ["deployment", fieldError("Required", "Choose a deployment before saving.")],
      ]);
      const controls = new Map([
        ["route-name", routeName],
        ["deployment", deployment],
      ]);

      expect(focusFirstInvalidField(errors, controls)).toBe(true);

      expect(routeName).toHaveFocus();
      expect(deployment).not.toHaveFocus();
    } finally {
      routeName.remove();
      deployment.remove();
    }
  });

  it("skips a control that can't take focus and reports none when no other can", () => {
    const disabled = document.createElement("input");
    disabled.disabled = true;
    const name = document.createElement("input");
    document.body.append(disabled, name);
    const errors = toFieldErrors([
      ["machine", fieldError("Couldn't load", "This site can't list its machines.")],
      ["name", fieldError("Required", "Enter a name.")],
    ]);

    try {
      expect(focusFirstInvalidField(errors, new Map([["machine", disabled]]))).toBe(false);
      expect(disabled).not.toHaveFocus();

      expect(
        focusFirstInvalidField(
          errors,
          new Map([
            ["machine", disabled],
            ["name", name],
          ]),
        ),
      ).toBe(true);
      expect(name).toHaveFocus();
    } finally {
      disabled.remove();
      name.remove();
    }
  });

  it("reports no focus when no invalid field has a control yet", () => {
    const errors = toFieldErrors([
      ["route-name", fieldError("Required", "Enter a route name before saving.")],
    ]);
    const focused = document.activeElement;

    expect(focusFirstInvalidField(errors, new Map([["route-name", null]]))).toBe(false);
    expect(document.activeElement).toBe(focused);
  });
});
