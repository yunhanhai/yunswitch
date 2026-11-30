import { createRef } from "react";
import { act, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi, beforeEach } from "vitest";
import { toast } from "sonner";

import {
  SkillsPage,
  getSkillsPageHeaderActions,
  type SkillsPageHandle,
} from "@/components/skills/SkillsPage";
import type {
  DiscoverableSkill,
  SkillRepo,
  SkillsShDiscoverableSkill,
  SkillsShSearchResult,
  InstalledSkill,
} from "@/lib/api/skills";

const installMutateAsyncMock = vi.fn();
let discoverableSkillsMock: DiscoverableSkill[] = [];
let skillReposMock: SkillRepo[] = [];
const refetchDiscoverableMock = vi.fn();
const refetchInstalledMock = vi.fn();
const refetchReposMock = vi.fn();
const refetchSearchMock = vi.fn();
const addRepoMock = vi.fn();
let installedSkillsMock: InstalledSkill[] = [];
let discoverableErrorMock = false;
let installedErrorMock = false;
let reposErrorMock = false;

// Stable cache so repeated renders see referentially-equal data.
// SkillsPage has `useEffect([skillsShResult, ...])` that calls setState — a
// fresh object every render would loop forever.
const searchCache = new Map<
  string,
  {
    data: SkillsShSearchResult | undefined;
    isLoading: boolean;
    isFetching: boolean;
    isPlaceholderData?: boolean;
    isError?: boolean;
  }
>();

const setSearchResult = (
  query: string,
  offset: number,
  result: SkillsShSearchResult | undefined,
  state: Partial<{
    isLoading: boolean;
    isFetching: boolean;
    isPlaceholderData: boolean;
    isError: boolean;
  }> = {},
) => {
  searchCache.set(`${query}:${offset}`, {
    data: result,
    isLoading: false,
    isFetching: false,
    ...state,
  });
};

vi.mock("sonner", () => ({
  toast: {
    success: vi.fn(),
    error: vi.fn(),
    info: vi.fn(),
    warning: vi.fn(),
  },
}));

vi.mock("@/hooks/useSkills", () => ({
  useDiscoverableSkills: () => ({
    data: discoverableSkillsMock,
    isLoading: false,
    isFetching: false,
    isError: discoverableErrorMock,
    refetch: refetchDiscoverableMock,
  }),
  useInstalledSkills: () => ({
    data: installedSkillsMock,
    isLoading: false,
    isError: installedErrorMock,
    refetch: refetchInstalledMock,
  }),
  useInstallSkill: () => ({
    mutateAsync: installMutateAsyncMock,
  }),
  useSkillRepos: () => ({
    data: skillReposMock,
    refetch: refetchReposMock,
    isError: reposErrorMock,
  }),
  useAddSkillRepo: () => ({
    mutateAsync: addRepoMock,
  }),
  useRemoveSkillRepo: () => ({
    mutateAsync: vi.fn(),
  }),
  useSearchSkillsSh: (query: string, _limit: number, offset: number) => {
    const cached = searchCache.get(`${query}:${offset}`);
    if (cached) return { ...cached, refetch: refetchSearchMock };
    return {
      data: undefined,
      isLoading: false,
      isFetching: false,
      refetch: refetchSearchMock,
    };
  },
}));

const makeSkillsShSkill = (
  overrides: Partial<SkillsShDiscoverableSkill> = {},
): SkillsShDiscoverableSkill => ({
  key: "agent-browser:owner-a:repo-a",
  name: "Agent Browser",
  directory: "agent-browser",
  repoOwner: "owner-a",
  repoName: "repo-a",
  repoBranch: "main",
  installs: 100,
  readmeUrl: "https://example.com/a",
  ...overrides,
});

const makeDiscoverableSkill = (
  overrides: Partial<DiscoverableSkill> = {},
): DiscoverableSkill => ({
  key: "repo-skill:owner-a:repo-a",
  name: "Repo Skill",
  description: "Skill from a configured repository",
  directory: "repo-skill",
  readmeUrl: "https://example.com/repo-skill",
  repoOwner: "owner-a",
  repoName: "repo-a",
  repoBranch: "main",
  ...overrides,
});

const makeSkillRepo = (overrides: Partial<SkillRepo> = {}): SkillRepo => ({
  owner: "owner-a",
  name: "repo-a",
  branch: "main",
  enabled: true,
  ...overrides,
});

describe("SkillsPage - skills.sh install (regression)", () => {
  beforeEach(() => {
    installMutateAsyncMock.mockReset();
    installMutateAsyncMock.mockResolvedValue({});
    discoverableSkillsMock = [];
    skillReposMock = [];
    installedSkillsMock = [];
    discoverableErrorMock = false;
    installedErrorMock = false;
    reposErrorMock = false;
    refetchDiscoverableMock.mockReset();
    refetchInstalledMock.mockReset();
    refetchReposMock.mockReset();
    refetchSearchMock.mockReset();
    addRepoMock.mockReset();
    searchCache.clear();
  });

  it("installs the second skill when two results share the same directory", async () => {
    const first = makeSkillsShSkill({
      key: "agent-browser:owner-a:repo-a",
      name: "Agent Browser A",
      repoOwner: "owner-a",
      repoName: "repo-a",
    });
    const second = makeSkillsShSkill({
      key: "agent-browser:owner-b:repo-b",
      name: "Agent Browser B",
      repoOwner: "owner-b",
      repoName: "repo-b",
    });

    setSearchResult("agent", 0, {
      skills: [first, second],
      totalCount: 2,
      query: "agent",
    });

    const ref = createRef<SkillsPageHandle>();
    render(<SkillsPage ref={ref} initialApp="claude" />);

    const user = userEvent.setup();

    // Switch to skills.sh source
    await user.click(screen.getByRole("button", { name: /skills\.sh/i }));

    // Type a query and submit
    const input = screen.getByPlaceholderText(
      "skills.skillssh.searchPlaceholder",
    );
    await user.type(input, "agent");
    await user.click(screen.getByRole("button", { name: "skills.search" }));

    // Wait for both cards to render
    await waitFor(() => {
      expect(screen.getByText("Agent Browser A")).toBeInTheDocument();
      expect(screen.getByText("Agent Browser B")).toBeInTheDocument();
    });

    // Click install on the SECOND card (Agent Browser B)
    const secondCard = screen
      .getByText("Agent Browser B")
      .closest("[data-skill-key]");
    expect(secondCard).not.toBeNull();
    const installButton = secondCard!.querySelector(
      "button:last-of-type",
    ) as HTMLButtonElement;
    expect(installButton).not.toBeNull();
    await user.click(installButton);
    expect(installMutateAsyncMock).not.toHaveBeenCalled();
    await user.click(
      screen.getByRole("button", { name: "skills.review.installConfirm" }),
    );

    // Verify the SECOND skill was passed to the install mutation, not the first
    await waitFor(() => {
      expect(installMutateAsyncMock).toHaveBeenCalledTimes(1);
    });
    const callArgs = installMutateAsyncMock.mock.calls[0][0];
    expect(callArgs.skill.repoOwner).toBe("owner-b");
    expect(callArgs.skill.repoName).toBe("repo-b");
    expect(callArgs.skill.name).toBe("Agent Browser B");
  });

  it("keeps skills.sh results when submitting the same query again", async () => {
    const figmaSkill = makeSkillsShSkill({
      key: "figma-use:figma:mcp-server-guide",
      name: "figma-use",
      directory: "figma-use",
      repoOwner: "figma",
      repoName: "mcp-server-guide",
    });

    setSearchResult("figma", 0, {
      skills: [figmaSkill],
      totalCount: 1,
      query: "figma",
    });

    render(<SkillsPage initialApp="claude" />);
    const user = userEvent.setup();

    await user.click(screen.getByRole("button", { name: /skills\.sh/i }));
    const input = screen.getByPlaceholderText(
      "skills.skillssh.searchPlaceholder",
    );
    await user.type(input, "figma");

    const searchButton = screen.getByRole("button", {
      name: "skills.search",
    });
    await user.click(searchButton);

    await waitFor(() => {
      expect(screen.getByText("figma-use")).toBeInTheDocument();
    });

    await user.click(searchButton);

    expect(screen.getByText("figma-use")).toBeInTheDocument();
  });

  it("shows the skills.sh loading state while a new query is fetching", async () => {
    const figmaSkill = makeSkillsShSkill({
      key: "figma-use:figma:mcp-server-guide",
      name: "figma-use",
      directory: "figma-use",
      repoOwner: "figma",
      repoName: "mcp-server-guide",
    });

    setSearchResult("figma", 0, {
      skills: [figmaSkill],
      totalCount: 1,
      query: "figma",
    });
    setSearchResult("react", 0, undefined, { isFetching: true });

    render(<SkillsPage initialApp="claude" />);
    const user = userEvent.setup();

    await user.click(screen.getByRole("button", { name: /skills\.sh/i }));
    const input = screen.getByPlaceholderText(
      "skills.skillssh.searchPlaceholder",
    );
    await user.type(input, "figma");

    const searchButton = screen.getByRole("button", {
      name: "skills.search",
    });
    await user.click(searchButton);

    await waitFor(() => {
      expect(screen.getByText("figma-use")).toBeInTheDocument();
    });

    await user.clear(input);
    await user.type(input, "react");
    await user.click(searchButton);

    expect(screen.getByText("skills.skillssh.loading")).toBeInTheDocument();
  });

  it("reports the effective skills.sh source to parent chrome", async () => {
    const onSourceChange = vi.fn();

    render(<SkillsPage initialApp="claude" onSourceChange={onSourceChange} />);

    await waitFor(() => {
      expect(onSourceChange).toHaveBeenCalledWith("skillssh");
    });
  });

  it("keeps the repository source when configured repositories return no discoverable skills", async () => {
    skillReposMock = [makeSkillRepo()];
    const onSourceChange = vi.fn();

    render(<SkillsPage initialApp="claude" onSourceChange={onSourceChange} />);

    await waitFor(() => {
      expect(onSourceChange).toHaveBeenCalledWith("repos");
    });
    expect(
      screen.getByPlaceholderText("skills.searchPlaceholder"),
    ).toBeVisible();
  });

  it("can switch back to repository results after discoverable skills refresh", async () => {
    const onSourceChange = vi.fn();
    const user = userEvent.setup();
    const { rerender } = render(
      <SkillsPage initialApp="claude" onSourceChange={onSourceChange} />,
    );

    await waitFor(() => {
      expect(onSourceChange).toHaveBeenCalledWith("skillssh");
    });

    await user.click(screen.getByRole("button", { name: /skills\.sh/i }));

    discoverableSkillsMock = [makeDiscoverableSkill()];
    skillReposMock = [makeSkillRepo()];
    rerender(
      <SkillsPage initialApp="claude" onSourceChange={onSourceChange} />,
    );

    await user.click(
      screen.getByRole("button", { name: "skills.searchSource.repos" }),
    );

    expect(screen.getByText("Repo Skill")).toBeInTheDocument();
    expect(onSourceChange).toHaveBeenCalledWith("repos");
  });

  it("exposes repository-only header actions for the parent chrome", () => {
    expect(
      getSkillsPageHeaderActions("repos").map((action) => action.key),
    ).toEqual(["refresh-repos", "manage-repos"]);
    expect(
      getSkillsPageHeaderActions("skillssh").map((action) => action.key),
    ).toEqual(["manage-repos"]);
  });

  it("installs from the automatically selected skills.sh source with no repositories", async () => {
    setSearchResult("agent", 0, {
      skills: [makeSkillsShSkill()],
      totalCount: 1,
      query: "agent",
    });
    const onOpenInstalled = vi.fn();
    render(<SkillsPage initialApp="codex" onOpenInstalled={onOpenInstalled} />);
    const user = userEvent.setup();
    await user.type(
      screen.getByPlaceholderText("skills.skillssh.searchPlaceholder"),
      "agent",
    );
    await user.click(screen.getByRole("button", { name: "skills.search" }));
    await user.click(
      await screen.findByRole("button", { name: "skills.discovery.installTo" }),
    );
    await user.click(
      screen.getByRole("button", { name: "skills.review.installConfirm" }),
    );
    expect(installMutateAsyncMock).toHaveBeenCalledWith({
      skill: expect.objectContaining({
        name: "Agent Browser",
        repoOwner: "owner-a",
      }),
      currentApp: "codex",
    });
    expect(screen.getByRole("status")).toHaveTextContent(
      "skills.discovery.nextStep",
    );
    await user.click(
      screen.getByRole("button", { name: "skills.discovery.manageInstalled" }),
    );
    expect(onOpenInstalled).toHaveBeenCalledOnce();
  });

  it("uses the explicitly selected app and locks every write control until installation settles", async () => {
    Element.prototype.scrollIntoView = vi.fn();
    skillReposMock = [makeSkillRepo()];
    discoverableSkillsMock = [
      makeDiscoverableSkill(),
      makeDiscoverableSkill({
        key: "second",
        name: "Second Skill",
        directory: "second",
      }),
    ];
    let finish!: () => void;
    installMutateAsyncMock.mockImplementation(
      () =>
        new Promise<void>((resolve) => {
          finish = resolve;
        }),
    );
    const navigation = vi.fn();
    const ref = createRef<SkillsPageHandle>();
    render(<SkillsPage ref={ref} onNavigationBlockedChange={navigation} />);
    const user = userEvent.setup();
    await user.click(screen.getByLabelText("skills.discovery.targetApp"));
    await user.click(screen.getByRole("option", { name: "Codex" }));
    await user.click(
      screen.getAllByRole("button", { name: "skills.discovery.installTo" })[0],
    );
    await user.click(
      screen.getByRole("button", { name: "skills.review.installConfirm" }),
    );
    expect(installMutateAsyncMock.mock.calls[0][0].currentApp).toBe("codex");
    expect(screen.getByLabelText("skills.discovery.targetApp")).toBeDisabled();
    expect(
      screen.getByRole("button", {
        name: "skills.discovery.installTo",
        hidden: true,
      }),
    ).toBeDisabled();
    expect(
      screen.getByRole("button", { name: /skills\.sh/i, hidden: true }),
    ).toBeDisabled();
    expect(navigation).toHaveBeenLastCalledWith(true);
    act(() => {
      ref.current?.openRepoManager();
      ref.current?.refresh();
    });
    expect(screen.queryByText("skills.repo.title")).not.toBeInTheDocument();
    expect(refetchDiscoverableMock).not.toHaveBeenCalled();
    await act(async () => finish());
    expect(navigation).toHaveBeenLastCalledWith(false);
    expect(screen.getByLabelText("skills.discovery.targetApp")).toBeEnabled();
  });

  it("offers management rather than a fake uninstall action for an installed result", async () => {
    const skill = makeDiscoverableSkill();
    skillReposMock = [makeSkillRepo()];
    discoverableSkillsMock = [skill];
    installedSkillsMock = [
      {
        ...skill,
        id: "installed",
        installedAt: 1,
        updatedAt: 1,
        apps: {
          claude: true,
          codex: false,
          gemini: false,
          opencode: false,
          openclaw: false,
          hermes: false,
          pi: false,
        },
      },
    ];
    const onOpenInstalled = vi.fn();
    render(<SkillsPage onOpenInstalled={onOpenInstalled} />);
    expect(
      screen.queryByRole("button", { name: "skills.uninstall" }),
    ).not.toBeInTheDocument();
    await userEvent.setup().click(
      screen.getByRole("button", {
        name: "skills.discovery.manageInstalled",
      }),
    );
    expect(onOpenInstalled).toHaveBeenCalledOnce();
    expect(installMutateAsyncMock).not.toHaveBeenCalled();
  });

  it("retains a failed installation notice and unlocks a retry", async () => {
    skillReposMock = [makeSkillRepo()];
    discoverableSkillsMock = [makeDiscoverableSkill()];
    installMutateAsyncMock.mockRejectedValueOnce(
      new Error("synthetic install failure"),
    );
    const navigation = vi.fn();
    render(<SkillsPage onNavigationBlockedChange={navigation} />);
    const user = userEvent.setup();
    await user.click(
      screen.getByRole("button", { name: "skills.discovery.installTo" }),
    );
    await user.click(
      screen.getByRole("button", { name: "skills.review.installConfirm" }),
    );
    expect(screen.getByRole("alert")).toHaveTextContent(
      "skills.discovery.installRecovery",
    );
    expect(
      screen.getByRole("button", { name: "skills.discovery.installTo" }),
    ).toBeEnabled();
    expect(navigation).toHaveBeenLastCalledWith(false);
    await user.click(
      screen.getByRole("button", { name: "skills.discovery.installTo" }),
    );
    await user.click(
      screen.getByRole("button", { name: "skills.review.installConfirm" }),
    );
    expect(installMutateAsyncMock).toHaveBeenCalledTimes(2);
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("shows retryable repository errors instead of reporting an empty catalog", async () => {
    reposErrorMock = true;
    discoverableErrorMock = true;
    render(<SkillsPage />);
    expect(screen.getByRole("alert")).toHaveTextContent(
      "skills.discovery.reposLoadFailed",
    );
    expect(screen.queryByText("skills.empty")).not.toBeInTheDocument();
    await userEvent
      .setup()
      .click(screen.getByRole("button", { name: "common.retry" }));
    expect(refetchReposMock).toHaveBeenCalledOnce();
    expect(refetchDiscoverableMock).toHaveBeenCalledOnce();
  });

  it("blocks installation while the authoritative installed list cannot be read", async () => {
    installedErrorMock = true;
    skillReposMock = [makeSkillRepo()];
    discoverableSkillsMock = [makeDiscoverableSkill()];
    render(<SkillsPage />);
    expect(
      screen.getByRole("button", {
        name: "skills.discovery.installTo",
        hidden: true,
      }),
    ).toBeDisabled();
    await userEvent
      .setup()
      .click(screen.getByRole("button", { name: "common.retry" }));
    expect(refetchInstalledMock).toHaveBeenCalledOnce();
  });

  it("uses the refreshed installed state after a partially completed installation fails", async () => {
    const skill = makeDiscoverableSkill();
    skillReposMock = [makeSkillRepo()];
    discoverableSkillsMock = [skill];
    installMutateAsyncMock.mockImplementationOnce(async () => {
      installedSkillsMock = [
        {
          ...skill,
          id: "partial-install",
          installedAt: 1,
          updatedAt: 1,
          apps: {
            claude: true,
            codex: false,
            gemini: false,
            opencode: false,
            openclaw: false,
            hermes: false,
            pi: false,
          },
        },
      ];
      throw new Error("synthetic app sync failure");
    });
    const onOpenInstalled = vi.fn();
    render(<SkillsPage onOpenInstalled={onOpenInstalled} />);
    await userEvent
      .setup()
      .click(
        screen.getByRole("button", { name: "skills.discovery.installTo" }),
      );
    await userEvent
      .setup()
      .click(
        screen.getByRole("button", { name: "skills.review.installConfirm" }),
      );
    expect(
      screen.queryByRole("button", { name: "skills.discovery.installTo" }),
    ).not.toBeInTheDocument();
    expect(screen.getByText("skills.installed")).toBeInTheDocument();
    expect(
      screen.getAllByRole("button", {
        name: "skills.discovery.manageInstalled",
      }),
    ).toHaveLength(2);
    expect(installMutateAsyncMock).toHaveBeenCalledOnce();
  });

  it("retries a failed skills.sh query instead of showing no results", async () => {
    setSearchResult("agent", 0, undefined, { isError: true });
    render(<SkillsPage />);
    const user = userEvent.setup();
    await user.type(
      screen.getByPlaceholderText("skills.skillssh.searchPlaceholder"),
      "agent",
    );
    await user.click(screen.getByRole("button", { name: "skills.search" }));
    expect(screen.getByRole("alert")).toHaveTextContent(
      "skills.discovery.searchFailed",
    );
    expect(
      screen.queryByText("skills.skillssh.noResults"),
    ).not.toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "common.retry" }));
    expect(refetchSearchMock).toHaveBeenCalledOnce();
  });

  it("preserves repository input on save failure and does not claim zero skills on discovery failure", async () => {
    addRepoMock
      .mockRejectedValueOnce(new Error("synthetic save failure"))
      .mockResolvedValueOnce(undefined);
    refetchDiscoverableMock.mockResolvedValue({ data: [], isError: true });
    const ref = createRef<SkillsPageHandle>();
    render(<SkillsPage ref={ref} />);
    act(() => ref.current?.openRepoManager());
    const user = userEvent.setup();
    const repoInput = screen.getByLabelText("skills.repo.url");
    await user.type(repoInput, "example/skills");
    await user.click(screen.getByRole("button", { name: "skills.repo.add" }));
    expect(repoInput).toHaveValue("example/skills");
    expect(screen.getByRole("alert")).toHaveTextContent(
      "synthetic save failure",
    );
    await user.click(screen.getByRole("button", { name: "skills.repo.add" }));
    expect(repoInput).toHaveValue("");
    expect(toast.warning).toHaveBeenCalledWith(
      "skills.discovery.repoSavedDiscoveryFailed",
    );
    expect(toast.success).not.toHaveBeenCalledWith(
      "skills.repo.addSuccess",
      expect.anything(),
    );
  });
});

it("requires an explicit install confirmation and cancellation writes nothing", async () => {
  skillReposMock = [makeSkillRepo()];
  discoverableSkillsMock = [makeDiscoverableSkill()];
  installMutateAsyncMock.mockReset();
  const navigation = vi.fn();
  render(
    <SkillsPage initialApp="codex" onNavigationBlockedChange={navigation} />,
  );
  const user = userEvent.setup();
  await user.click(
    screen.getByRole("button", { name: "skills.discovery.installTo" }),
  );
  expect(installMutateAsyncMock).not.toHaveBeenCalled();
  expect(screen.getByRole("dialog")).toHaveTextContent(
    "skills.review.onlineBody",
  );
  expect(navigation).toHaveBeenLastCalledWith(true);
  await user.click(screen.getByRole("button", { name: "common.cancel" }));
  expect(installMutateAsyncMock).not.toHaveBeenCalled();
  expect(navigation).toHaveBeenLastCalledWith(false);
});
