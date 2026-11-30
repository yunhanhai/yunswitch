import { act, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { RepoManagerPanel } from "@/components/skills/RepoManagerPanel";

const repo = {
  owner: "example",
  name: "skills",
  branch: "main",
  enabled: true,
};

describe("RepoManagerPanel", () => {
  it("keeps failed inputs and allows a corrected retry", async () => {
    const onAdd = vi
      .fn()
      .mockRejectedValueOnce(new Error("synthetic failure"))
      .mockResolvedValueOnce(undefined);
    render(
      <RepoManagerPanel
        repos={[]}
        skills={[]}
        onAdd={onAdd}
        onRemove={vi.fn()}
        onClose={vi.fn()}
      />,
    );
    const user = userEvent.setup();
    const url = screen.getByLabelText("skills.repo.url");
    const branch = screen.getByLabelText("skills.repo.branch");
    await user.type(url, "https://github.com/example/skills/");
    await user.type(branch, " feature/test ");
    await user.click(screen.getByRole("button", { name: "skills.repo.add" }));
    expect(url).toHaveValue("https://github.com/example/skills/");
    expect(branch).toHaveValue(" feature/test ");
    expect(screen.getByRole("alert")).toHaveTextContent("synthetic failure");
    await user.click(screen.getByRole("button", { name: "skills.repo.add" }));
    expect(onAdd).toHaveBeenLastCalledWith({ ...repo, branch: "feature/test" });
    expect(url).toHaveValue("");
    expect(branch).toHaveValue("");
  });

  it("prevents leaving and competing repository mutations while saving", async () => {
    let finish!: () => void;
    const onAdd = vi.fn(
      () =>
        new Promise<void>((resolve) => {
          finish = resolve;
        }),
    );
    const onRemove = vi.fn();
    const onClose = vi.fn();
    render(
      <RepoManagerPanel
        repos={[repo]}
        skills={[]}
        onAdd={onAdd}
        onRemove={onRemove}
        onClose={onClose}
      />,
    );
    const user = userEvent.setup();
    await user.type(
      screen.getByLabelText("skills.repo.url"),
      "another/repository",
    );
    await user.click(screen.getByRole("button", { name: "skills.repo.add" }));
    expect(screen.getByLabelText("skills.repo.url")).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "skills.discovery.removeRepo" }),
    ).toBeDisabled();
    await user.click(screen.getAllByRole("button")[0]);
    await user.keyboard("{Escape}");
    expect(onClose).not.toHaveBeenCalled();
    expect(onAdd).toHaveBeenCalledOnce();
    expect(onRemove).not.toHaveBeenCalled();
    await act(async () => finish());
    await user.click(screen.getAllByRole("button")[0]);
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("keeps a failed removal visible and exposes a retry without losing the repository", async () => {
    const onRemove = vi
      .fn()
      .mockRejectedValueOnce(new Error("synthetic failure"))
      .mockResolvedValueOnce(undefined);
    render(
      <RepoManagerPanel
        repos={[repo]}
        skills={[]}
        onAdd={vi.fn()}
        onRemove={onRemove}
        onClose={vi.fn()}
        discoveryFailed
      />,
    );
    const user = userEvent.setup();
    expect(
      screen.getByText("skills.discovery.countUnavailable"),
    ).toBeInTheDocument();
    await user.click(
      screen.getByRole("button", { name: "skills.discovery.removeRepo" }),
    );
    expect(screen.getByRole("alert")).toHaveTextContent(
      "skills.discovery.repoRemoveFailed",
    );
    expect(screen.getByText("example/skills")).toBeInTheDocument();
    await user.click(
      screen.getByRole("button", { name: "skills.discovery.removeRepo" }),
    );
    expect(onRemove).toHaveBeenCalledTimes(2);
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });
});
