import { useState } from "react";
import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it } from "vitest";
import { FullScreenPanel } from "@/components/common/FullScreenPanel";

const Panels = ({ innerOpen }: { innerOpen: boolean }) => (
  <>
    <FullScreenPanel isOpen title="Outer" onClose={() => undefined}>
      outer
    </FullScreenPanel>
    <FullScreenPanel isOpen={innerOpen} title="Inner" onClose={() => undefined}>
      inner
    </FullScreenPanel>
  </>
);

describe("FullScreenPanel body scroll locking", () => {
  afterEach(() => {
    document.body.style.overflow = "";
  });

  it("keeps the body locked when a nested panel closes", () => {
    document.body.style.overflow = "clip";
    const view = render(<Panels innerOpen />);

    expect(document.body.style.overflow).toBe("hidden");

    view.rerender(<Panels innerOpen={false} />);
    expect(document.body.style.overflow).toBe("hidden");

    view.unmount();
    expect(document.body.style.overflow).toBe("clip");
  });
});

it("focuses the fullscreen dialog, cycles keyboard focus and restores the trigger", async () => {
  function TestPanel() {
    const [open, setOpen] = useState(false);
    return (
      <>
        <button onClick={() => setOpen(true)}>Open channel</button>
        <FullScreenPanel
          modal
          isOpen={open}
          title="Edit channel"
          onClose={() => setOpen(false)}
          footer={<button>Preview changes</button>}
        >
          <input aria-label="Channel name" />
        </FullScreenPanel>
      </>
    );
  }

  const user = userEvent.setup();
  render(<TestPanel />);
  const trigger = screen.getByRole("button", { name: "Open channel" });
  await user.click(trigger);
  const dialog = screen.getByRole("dialog", { name: "Edit channel" });
  expect(within(dialog).getByRole("heading")).toHaveFocus();
  expect(screen.queryByRole("button", { name: "Open channel" })).toBeNull();

  await user.tab();
  const field = within(dialog).getByRole("textbox");
  expect(field).toHaveFocus();
  await user.keyboard("{Escape}");
  expect(field).toHaveFocus();

  await user.tab();
  expect(
    within(dialog).getByRole("button", { name: "Preview changes" }),
  ).toHaveFocus();
  await user.tab();
  const back = within(dialog).getByRole("button", { name: "common.back" });
  expect(back).toHaveFocus();
  await user.tab({ shift: true });
  expect(
    within(dialog).getByRole("button", { name: "Preview changes" }),
  ).toHaveFocus();

  await user.keyboard("{Escape}");
  await waitFor(() => expect(trigger).toHaveFocus());
});
