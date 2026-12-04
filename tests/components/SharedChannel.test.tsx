import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import i18n from "i18next";
import zh from "@/i18n/locales/zh.json";
import { UniversalProviderFormModal } from "@/components/universal/UniversalProviderFormModal";
import { UniversalProviderPanel } from "@/components/universal/UniversalProviderPanel";
import { ChannelWorkbenchStatus } from "@/components/universal/ChannelWorkbenchStatus";
import { universalProvidersApi } from "@/lib/api";
import type {
  ChannelChangePreview,
  ChannelStatus,
  SharedChannelSaveResult,
  UniversalProvider,
} from "@/types";

vi.mock("@/components/common/FullScreenPanel", () => ({
  FullScreenPanel: ({
    isOpen,
    title,
    children,
    footer,
    onClose,
  }: {
    isOpen: boolean;
    title: string;
    children: React.ReactNode;
    footer: React.ReactNode;
    onClose: () => void;
  }) =>
    isOpen ? (
      <section>
        <h1>{title}</h1>
        <button onClick={onClose}>Back</button>
        {children}
        {footer}
      </section>
    ) : null,
}));
vi.mock("@/components/ProviderIcon", () => ({ ProviderIcon: () => null }));
vi.mock("@/lib/api", () => ({
  universalProvidersApi: {
    save: vi.fn(),
    resync: vi.fn(),
    preview: vi.fn(),
    previewChange: vi.fn(),
    applyChange: vi.fn(),
    listLinkCandidates: vi.fn(),
    previewLink: vi.fn(),
    linkExisting: vi.fn(),
    retryClient: vi.fn(),
    status: vi.fn(),
    getAll: vi.fn(),
    get: vi.fn(),
    delete: vi.fn(),
  },
}));

const complete: SharedChannelSaveResult = {
  saved: true,
  syncedApps: ["claude", "codex"],
  failedApps: [],
};
const channel = (): UniversalProvider => ({
  id: "synthetic-channel",
  name: "Synthetic shared channel",
  providerType: "custom_gateway",
  apps: { claude: true, codex: true, gemini: false },
  baseUrl: "http://127.0.0.1:18888",
  apiKey: "synthetic-key-do-not-use",
  models: {
    claude: { model: "synthetic-claude" },
    codex: { model: "synthetic-codex" },
  },
});

const preview = (): ChannelChangePreview => ({
  token: "opaque-proof",
  expiresAt: Date.now() + 300_000,
  apps: [
    {
      app: "codex",
      action: "update",
      current: false,
      before: { model: "old-model" },
      after: {
        baseUrl: "http://127.0.0.1:18888/custom/v2",
        model: "new-model",
      },
      credentialChanged: true,
      connectionChanged: true,
    },
  ],
});
async function previewAndConfirm() {
  fireEvent.click(
    screen.getByRole("button", { name: zh.channelWorkbench.preview }),
  );
  fireEvent.click(
    await screen.findByRole("button", { name: zh.channelWorkbench.confirm }),
  );
}

beforeEach(() => {
  i18n.addResourceBundle("zh", "translation", zh, true, true);
  vi.mocked(universalProvidersApi.getAll).mockResolvedValue({});
  vi.mocked(universalProvidersApi.save).mockResolvedValue(complete);
  vi.mocked(universalProvidersApi.applyChange).mockResolvedValue(complete);
  vi.mocked(universalProvidersApi.previewChange).mockImplementation(async () =>
    preview(),
  );
  vi.mocked(universalProvidersApi.status).mockResolvedValue({
    observedAt: Date.now(),
    proxyRunning: false,
    apps: [
      {
        app: "codex",
        providerId: "child",
        saved: true,
        current: true,
        sync: "unknown",
        takeover: null,
        evidence: { state: "unknown" },
      },
    ],
  });
});

describe("shared channel form", () => {
  it("does not expire a preview after a partial result has already been committed", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    try {
      render(
        <UniversalProviderFormModal
          isOpen
          onClose={vi.fn()}
          onSave={vi.fn().mockResolvedValue({
            saved: true,
            syncedApps: ["codex"],
            failedApps: ["claude"],
          })}
          editingProvider={channel()}
        />,
      );
      await act(async () => {
        fireEvent.click(
          screen.getByRole("button", { name: zh.channelWorkbench.preview }),
        );
      });
      await act(async () => {
        fireEvent.click(
          screen.getByRole("button", { name: zh.channelWorkbench.confirm }),
        );
      });
      await act(async () => {
        vi.advanceTimersByTime(300001);
      });
      expect(screen.getByRole("status")).toHaveTextContent("Claude Code");
      expect(screen.queryByRole("alert")).not.toBeInTheDocument();
      expect(
        screen.getByRole("button", { name: zh.channelWorkbench.repair }),
      ).toBeInTheDocument();
    } finally {
      vi.useRealTimers();
    }
  });
  it("cancels the reviewed change without applying or synchronizing", async () => {
    const save = vi.fn();
    const close = vi.fn();
    render(
      <UniversalProviderFormModal
        isOpen
        onClose={close}
        onSave={save}
        editingProvider={channel()}
      />,
    );
    fireEvent.click(
      screen.getByRole("button", { name: zh.channelWorkbench.preview }),
    );
    await screen.findByRole("button", { name: zh.channelWorkbench.confirm });
    expect(save).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "取消" }));
    expect(close).toHaveBeenCalledOnce();
    expect(save).not.toHaveBeenCalled();
    expect(universalProvidersApi.retryClient).not.toHaveBeenCalled();
  });
  it("preserves original child IDs and authentication transport while rotating a linked key", async () => {
    const linked = channel();
    linked.childIds = { claude: "old-claude", codex: "old-codex" };
    linked.connections = {
      claude: { apiKeyField: "ANTHROPIC_API_KEY", apiFormat: "anthropic" },
    };
    const onSave = vi.fn().mockResolvedValue(complete);
    render(
      <UniversalProviderFormModal
        isOpen
        onClose={vi.fn()}
        onSave={onSave}
        editingProvider={linked}
      />,
    );
    fireEvent.change(screen.getByLabelText("共享 API Key"), {
      target: { value: "synthetic-rotated-key" },
    });
    expect(
      screen.getAllByText(zh.universalProvider.link.disableHint),
    ).toHaveLength(2);
    await previewAndConfirm();
    await waitFor(() => expect(onSave).toHaveBeenCalledOnce());
    expect(onSave.mock.calls[0][0]).toMatchObject({
      childIds: linked.childIds,
      connections: linked.connections,
      apiKey: "synthetic-rotated-key",
    });
  });

  it("shows a legacy upstream protocol and allows changing it to the native protocol", async () => {
    const legacy = channel();
    legacy.meta = { apiFormat: "openai_chat" };
    legacy.connections = { codex: { baseUrl: "http://127.0.0.1:18889" } };
    const onSave = vi.fn().mockResolvedValue(complete);
    render(
      <UniversalProviderFormModal
        isOpen
        onClose={vi.fn()}
        onSave={onSave}
        editingProvider={legacy}
      />,
    );
    const protocol = document.getElementById("shared-codex-apiFormat")!;
    expect(protocol).toHaveValue("openai_chat");
    fireEvent.change(protocol, { target: { value: "openai_responses" } });
    await previewAndConfirm();
    await waitFor(() => expect(onSave).toHaveBeenCalled());
    expect(onSave.mock.calls[0][0].connections.codex.apiFormat).toBe(
      "openai_responses",
    );
  });

  it("saves one channel for two clients with independent paths and protocols", async () => {
    const save = vi.fn().mockResolvedValue(complete);
    const close = vi.fn();
    render(
      <UniversalProviderFormModal
        isOpen
        onClose={close}
        onSave={save}
        initialApp="claude"
      />,
    );
    expect(screen.getByRole("switch", { name: "Claude Code" })).toHaveAttribute(
      "aria-checked",
      "true",
    );
    expect(screen.getByRole("switch", { name: "Codex" })).toHaveAttribute(
      "aria-checked",
      "false",
    );
    fireEvent.change(screen.getByLabelText("共享 API 地址"), {
      target: { value: "http://127.0.0.1:18888" },
    });
    fireEvent.change(screen.getByLabelText("共享 API Key"), {
      target: { value: "synthetic-key" },
    });
    fireEvent.click(screen.getByRole("switch", { name: "Codex" }));
    fireEvent.change(document.getElementById("shared-codex-baseUrl")!, {
      target: { value: "http://127.0.0.1:18888/custom/v2" },
    });
    fireEvent.change(document.getElementById("shared-codex-apiFormat")!, {
      target: { value: "openai_chat" },
    });
    expect(
      screen.getByText(zh.universalProvider.routingRequired),
    ).toBeInTheDocument();
    await previewAndConfirm();
    await waitFor(() => expect(save).toHaveBeenCalledTimes(1));
    expect(save.mock.calls[0][0]).toMatchObject({
      apps: { claude: true, codex: true, gemini: false },
      apiKey: "synthetic-key",
      connections: {
        codex: {
          baseUrl: "http://127.0.0.1:18888/custom/v2",
          apiFormat: "openai_chat",
        },
      },
    });
    await waitFor(() => expect(close).toHaveBeenCalledOnce());
  });

  it("awaits saving, prevents duplicate submissions and keeps input after rejection", async () => {
    let reject!: (error: Error) => void;
    const save = vi.fn().mockImplementation(
      () =>
        new Promise((_, fail) => {
          reject = fail;
        }),
    );
    const close = vi.fn();
    render(
      <UniversalProviderFormModal
        isOpen
        onClose={close}
        onSave={save}
        editingProvider={channel()}
      />,
    );
    fireEvent.change(screen.getByLabelText("名称"), {
      target: { value: "Retained draft" },
    });
    await previewAndConfirm();
    const apply = screen.getByRole("button", { name: "正在保存…" });
    expect(apply).toHaveAttribute("aria-disabled", "true");
    fireEvent.click(apply);
    fireEvent.click(screen.getByRole("button", { name: "Back" }));
    expect(close).not.toHaveBeenCalled();
    await act(async () =>
      reject(new Error("raw-secret-error-must-not-render")),
    );
    expect(screen.getByRole("alert")).toHaveTextContent(
      zh.channelWorkbench.applyError,
    );
    expect(screen.getByRole("alert")).toHaveFocus();
    expect(screen.getByLabelText("名称")).toHaveValue("Retained draft");
    expect(screen.getByLabelText("共享 API Key")).toHaveValue(
      "synthetic-key-do-not-use",
    );
    expect(document.body).not.toHaveTextContent(
      "raw-secret-error-must-not-render",
    );
    expect(save).toHaveBeenCalledOnce();
    expect(close).not.toHaveBeenCalled();
  });

  it("retains the same ID for a saved channel whose live sync needs retry", async () => {
    const save = vi.fn().mockResolvedValueOnce({
      saved: true,
      syncedApps: ["claude"],
      failedApps: ["codex"],
    });
    vi.mocked(universalProvidersApi.retryClient)
      .mockRejectedValueOnce(new Error("raw-secret-error-must-not-render"))
      .mockResolvedValueOnce(complete);
    const close = vi.fn();
    render(<UniversalProviderFormModal isOpen onClose={close} onSave={save} />);
    fireEvent.change(screen.getByLabelText("共享 API 地址"), {
      target: { value: "http://127.0.0.1:18888" },
    });
    fireEvent.change(screen.getByLabelText("共享 API Key"), {
      target: { value: "synthetic-key" },
    });
    await previewAndConfirm();
    await waitFor(() =>
      expect(screen.getByRole("status")).toHaveTextContent("Codex"),
    );
    expect(close).not.toHaveBeenCalled();
    expect(screen.queryByLabelText("共享 API Key")).not.toBeInTheDocument();
    fireEvent.click(
      screen.getByRole("button", { name: zh.channelWorkbench.retryFailed }),
    );
    const feedback = await screen.findByRole("alert");
    expect(feedback).toHaveTextContent("Codex");
    expect(feedback).not.toHaveTextContent("raw-secret-error-must-not-render");
    expect(feedback).toHaveFocus();
    fireEvent.click(
      screen.getByRole("button", { name: zh.channelWorkbench.retryFailed }),
    );
    await waitFor(() => expect(close).toHaveBeenCalledOnce());
    expect(save).toHaveBeenCalledOnce();
    expect(universalProvidersApi.retryClient).toHaveBeenCalledWith(
      save.mock.calls[0][0].id,
      "codex",
    );
    expect(universalProvidersApi.retryClient).toHaveBeenCalledTimes(2);
  });

  it("does not replace an open draft when the saved provider list refreshes", () => {
    const props = {
      isOpen: true,
      onClose: vi.fn(),
      onSave: vi.fn().mockResolvedValue(complete),
    };
    const { rerender } = render(
      <UniversalProviderFormModal {...props} editingProvider={channel()} />,
    );
    fireEvent.change(screen.getByLabelText("名称"), {
      target: { value: "Unsaved draft" },
    });
    rerender(
      <UniversalProviderFormModal
        {...props}
        editingProvider={{ ...channel(), name: "Refreshed stored value" }}
      />,
    );
    expect(screen.getByLabelText("名称")).toHaveValue("Unsaved draft");
  });

  it("resyncs the saved channel after detach changes its binding map", async () => {
    const linked = {
      ...channel(),
      childIds: { claude: "existing-claude", codex: "existing-codex" },
    };
    const save = vi.fn().mockResolvedValue({
      saved: true,
      syncedApps: [],
      failedApps: ["codex"],
    });
    vi.mocked(universalProvidersApi.retryClient).mockResolvedValue(complete);
    const close = vi.fn();
    render(
      <UniversalProviderFormModal
        isOpen
        onClose={close}
        onSave={save}
        editingProvider={linked}
      />,
    );
    fireEvent.click(screen.getByRole("switch", { name: "Claude Code" }));
    await previewAndConfirm();
    await screen.findByRole("status");
    fireEvent.click(
      screen.getByRole("button", { name: zh.channelWorkbench.retryFailed }),
    );
    await waitFor(() => expect(close).toHaveBeenCalledOnce());
    expect(save).toHaveBeenCalledOnce();
    expect(universalProvidersApi.retryClient).toHaveBeenCalledWith(
      linked.id,
      "codex",
    );
  });

  it("previews only a backend-generated masked configuration and invalidates stale preview", async () => {
    render(
      <UniversalProviderFormModal
        isOpen
        onClose={vi.fn()}
        onSave={vi.fn()}
        editingProvider={channel()}
      />,
    );
    expect(universalProvidersApi.previewChange).not.toHaveBeenCalled();
    fireEvent.click(
      screen.getByRole("button", { name: zh.channelWorkbench.preview }),
    );
    await waitFor(() =>
      expect(screen.getByText(/new-model/)).toBeInTheDocument(),
    );
    expect(document.body).not.toHaveTextContent("synthetic-key-do-not-use");
    expect(screen.getByText(/new-model/)).toHaveTextContent("custom/v2");
    fireEvent.click(
      screen.getByRole("button", { name: zh.channelWorkbench.editDraft }),
    );
    fireEvent.change(screen.getByLabelText("共享 API 地址"), {
      target: { value: "http://127.0.0.1:18889" },
    });
    expect(screen.queryByText(/new-model/)).not.toBeInTheDocument();
  });

  it("discards a preview that returns after the draft changes", async () => {
    let resolve!: (value: ChannelChangePreview) => void;
    vi.mocked(universalProvidersApi.previewChange).mockImplementation(
      () =>
        new Promise((done) => {
          resolve = done;
        }),
    );
    render(
      <UniversalProviderFormModal
        isOpen
        onClose={vi.fn()}
        onSave={vi.fn()}
        editingProvider={channel()}
      />,
    );
    fireEvent.click(
      screen.getByRole("button", { name: zh.channelWorkbench.preview }),
    );
    fireEvent.change(screen.getByLabelText("名称"), {
      target: { value: "New draft" },
    });
    await act(async () =>
      resolve({
        ...preview(),
        apps: [{ ...preview().apps[0], after: { stale: "old-preview" } }],
      }),
    );
    expect(document.body).not.toHaveTextContent("old-preview");
  });

  it("focuses the invalid client URL and previews the corrected draft on form submission", async () => {
    const onSave = vi.fn();
    const user = userEvent.setup();
    render(
      <UniversalProviderFormModal
        isOpen
        onClose={vi.fn()}
        onSave={onSave}
        editingProvider={channel()}
      />,
    );
    const codexUrl = screen.getByLabelText(zh.universalProvider.appBaseUrl, {
      selector: "#shared-codex-baseUrl",
    });
    fireEvent.change(codexUrl, {
      target: { value: "ftp://127.0.0.1" },
    });
    await user.click(
      screen.getByRole("button", { name: zh.channelWorkbench.preview }),
    );
    expect(codexUrl).toHaveFocus();
    expect(codexUrl).toHaveAttribute("aria-invalid", "true");
    expect(codexUrl).toHaveAccessibleDescription(
      zh.channelWorkbench.invalidApiUrl,
    );
    expect(universalProvidersApi.previewChange).not.toHaveBeenCalled();

    fireEvent.change(codexUrl, {
      target: { value: "http://127.0.0.1:18888/codex" },
    });
    fireEvent.submit(codexUrl.closest("form")!);
    expect(
      await screen.findByRole("heading", {
        name: zh.channelWorkbench.preview,
      }),
    ).toHaveFocus();
    expect(onSave).not.toHaveBeenCalled();

    await user.click(
      screen.getByRole("button", { name: zh.channelWorkbench.editDraft }),
    );
    expect(screen.getByLabelText(zh.universalProvider.name)).toHaveFocus();
    expect(
      screen.getByLabelText(zh.universalProvider.appBaseUrl, {
        selector: "#shared-codex-baseUrl",
      }),
    ).toHaveValue("http://127.0.0.1:18888/codex");
  });

  it("requires at least one selected client", () => {
    render(
      <UniversalProviderFormModal
        isOpen
        onClose={vi.fn()}
        onSave={vi.fn()}
        editingProvider={channel()}
      />,
    );
    fireEvent.click(screen.getByRole("switch", { name: "Claude Code" }));
    fireEvent.click(screen.getByRole("switch", { name: "Codex" }));
    expect(
      screen.getByRole("button", { name: zh.channelWorkbench.preview }),
    ).toBeDisabled();
    expect(screen.getByRole("alert")).toHaveTextContent(
      zh.universalProvider.selectApp,
    );
  });
});

describe("shared channel panel", () => {
  it("searches channel names locally and restores focus when clearing the search", async () => {
    const first = { ...channel(), name: "East gateway" };
    const second = { ...channel(), id: "other", name: "West gateway" };
    vi.mocked(universalProvidersApi.getAll).mockResolvedValue({
      [first.id]: first,
      [second.id]: second,
    });
    render(<UniversalProviderPanel />);
    const search = await screen.findByRole("textbox", {
      name: zh.channelWorkbench.search,
    });
    fireEvent.change(search, { target: { value: " WEST " } });
    expect(
      screen.getByRole("heading", { name: second.name }),
    ).toBeInTheDocument();
    expect(screen.queryByRole("heading", { name: first.name })).toBeNull();
    fireEvent.change(search, { target: { value: first.apiKey } });
    expect(screen.getByRole("status")).toHaveTextContent(
      zh.channelWorkbench.noMatches,
    );
    fireEvent.click(screen.getByRole("button", { name: zh.common.clear }));
    expect(search).toHaveFocus();
    expect(
      screen.getByRole("heading", { name: first.name }),
    ).toBeInTheDocument();
    expect(universalProvidersApi.getAll).toHaveBeenCalledOnce();
  });

  it("opens the requested client status by keyboard and shows only the shared host in the list", async () => {
    const original = {
      ...channel(),
      baseUrl:
        "https://synthetic-user:synthetic-password@example.test:8443/private-path?key=synthetic-query#private-fragment",
    };
    vi.mocked(universalProvidersApi.getAll).mockResolvedValue({
      [original.id]: original,
    });
    const user = userEvent.setup();
    render(<UniversalProviderPanel />);

    expect(await screen.findByText("example.test:8443")).toBeInTheDocument();
    expect(
      screen.queryByText(
        /synthetic-user|synthetic-password|private-path|synthetic-query|private-fragment/,
      ),
    ).not.toBeInTheDocument();
    expect(universalProvidersApi.status).not.toHaveBeenCalled();

    screen
      .getByRole("button", { name: `Codex ${zh.channelWorkbench.openStatus}` })
      .focus();
    await user.keyboard("{Enter}");
    const status = await screen.findByTestId("channel-workbench-status");
    const codex = await within(status).findByRole("heading", { name: "Codex" });
    expect(codex).toHaveFocus();
    expect(universalProvidersApi.status).toHaveBeenCalledOnce();
    expect(universalProvidersApi.status).toHaveBeenCalledWith(original.id);
    expect(universalProvidersApi.retryClient).not.toHaveBeenCalled();
  });

  it("focuses a safe status read error and keeps the retry control focused on recovery", async () => {
    const original = channel();
    vi.mocked(universalProvidersApi.getAll).mockResolvedValue({
      [original.id]: original,
    });
    vi.mocked(universalProvidersApi.status).mockRejectedValueOnce(
      new Error("hidden-synthetic-read-error"),
    );
    const user = userEvent.setup();
    render(<UniversalProviderPanel />);

    const trigger = await screen.findByRole("button", {
      name: `Codex ${zh.channelWorkbench.openStatus}`,
    });
    trigger.focus();
    await user.keyboard("{Enter}");
    const status = await screen.findByTestId("channel-workbench-status");
    const alert = await within(status).findByRole("alert");
    expect(alert).toHaveFocus();
    expect(alert).toHaveTextContent(zh.channelWorkbench.statusError);
    expect(alert).not.toHaveTextContent("hidden-synthetic-read-error");
    await user.tab();
    const retry = within(status).getByRole("button", {
      name: zh.channelWorkbench.retryStatus,
    });
    expect(retry).toHaveFocus();
    await user.keyboard("{Enter}");

    expect(
      await within(status).findByRole("heading", { name: "Codex" }),
    ).toBeInTheDocument();
    expect(retry).toHaveFocus();
    expect(retry).toHaveAccessibleName(zh.common.refresh);
    expect(universalProvidersApi.retryClient).not.toHaveBeenCalled();
  });

  it("moves focus from a disappearing status action to the read retry", async () => {
    const original = channel();
    vi.mocked(universalProvidersApi.getAll).mockResolvedValue({
      [original.id]: original,
    });
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    try {
      render(<UniversalProviderPanel />);
      fireEvent.click(
        await screen.findByRole("button", { name: zh.channelWorkbench.status }),
      );
      const sync = await screen.findByRole("button", {
        name: zh.channelWorkbench.syncSaved,
      });
      sync.focus();
      expect(sync).toHaveFocus();
      vi.mocked(universalProvidersApi.status).mockRejectedValueOnce(
        new Error("synthetic background read failure"),
      );
      await act(async () => {
        vi.advanceTimersByTime(5000);
      });
      expect(
        screen.getByRole("button", { name: zh.channelWorkbench.retryStatus }),
      ).toHaveFocus();
      expect(sync).not.toBeInTheDocument();
      expect(universalProvidersApi.retryClient).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
  });

  it("keeps a partial failure on the affected client when returning to status", async () => {
    const original = channel();
    vi.mocked(universalProvidersApi.getAll).mockResolvedValue({
      [original.id]: original,
    });
    vi.mocked(universalProvidersApi.applyChange).mockResolvedValueOnce({
      ...complete,
      syncedApps: ["claude"],
      failedApps: ["codex"],
    });
    render(<UniversalProviderPanel />);

    fireEvent.click(
      await screen.findByRole("button", { name: zh.common.edit }),
    );
    await previewAndConfirm();
    fireEvent.click(
      await screen.findByRole("button", { name: zh.channelWorkbench.repair }),
    );
    const status = await screen.findByTestId("channel-workbench-status");
    const notice = await within(status).findByRole("alert");
    expect(notice).toHaveTextContent(zh.channelWorkbench.syncError);
    expect(notice.closest("[data-channel-client]")).toHaveAttribute(
      "data-channel-client",
      "codex",
    );
    expect(
      screen.getByRole("button", {
        name: `Codex ${zh.channelWorkbench.syncFailedLabel} ${zh.channelWorkbench.openStatus}`,
      }),
    ).toBeInTheDocument();
    expect(universalProvidersApi.retryClient).not.toHaveBeenCalled();
  });

  it("opens the saved linked channel and shows the failed client when leaving a partial link", async () => {
    const linked = { ...channel(), name: "Linked gateway" };
    vi.mocked(universalProvidersApi.getAll)
      .mockResolvedValueOnce({})
      .mockResolvedValueOnce({ [linked.id]: linked });
    vi.mocked(universalProvidersApi.listLinkCandidates).mockResolvedValue({
      claude: [{ id: "claude-entry", name: "Claude entry", eligible: true }],
      codex: [{ id: "codex-entry", name: "Codex entry", eligible: true }],
    });
    vi.mocked(universalProvidersApi.previewLink).mockResolvedValue({
      token: "synthetic-link-preview",
      expiresAt: Date.now() + 300_000,
      keySource: "claude",
      credentialsDiffer: true,
      apps: [],
    });
    vi.mocked(universalProvidersApi.linkExisting).mockResolvedValue({
      ...complete,
      channelId: linked.id,
      syncedApps: ["claude"],
      failedApps: ["codex"],
    });
    render(<UniversalProviderPanel />);
    fireEvent.click(screen.getByTestId("shared-channel-link-open"));
    await screen.findByRole("option", { name: "Claude entry" });
    for (const [id, value] of [
      ["name", linked.name],
      ["claude", "claude-entry"],
      ["codex", "codex-entry"],
      ["key-source", "claude"],
    ]) {
      fireEvent.change(screen.getByTestId(`link-channel-${id}`), {
        target: { value },
      });
    }
    fireEvent.click(screen.getByTestId("link-channel-preview"));
    fireEvent.click(await screen.findByTestId("link-channel-confirm"));
    await screen.findByText(zh.universalProvider.link.partialTitle);
    const repair = screen.getByRole("button", {
      name: zh.channelWorkbench.repair,
    });
    await waitFor(() => expect(repair).toBeEnabled());
    fireEvent.click(repair);
    const status = await screen.findByTestId("channel-workbench-status");
    const failure = await within(status).findByText(
      zh.channelWorkbench.syncError,
    );
    expect(failure.closest("[data-channel-client]")).toHaveAttribute(
      "data-channel-client",
      "codex",
    );
    expect(universalProvidersApi.status).toHaveBeenCalledWith(linked.id);
    expect(universalProvidersApi.retryClient).not.toHaveBeenCalled();
  });

  it("reveals the saved channel when its new name falls outside the search", async () => {
    const original = channel();
    const updated = { ...original, name: "Renamed gateway" };
    vi.mocked(universalProvidersApi.getAll)
      .mockResolvedValueOnce({ [original.id]: original })
      .mockResolvedValueOnce({ [original.id]: updated });
    render(<UniversalProviderPanel />);
    const search = await screen.findByRole("textbox", {
      name: zh.channelWorkbench.search,
    });
    fireEvent.change(search, { target: { value: "Synthetic" } });
    fireEvent.click(screen.getByRole("button", { name: zh.common.edit }));
    fireEvent.change(screen.getByLabelText(zh.universalProvider.name), {
      target: { value: updated.name },
    });
    await previewAndConfirm();
    expect(
      await screen.findByRole("heading", { name: updated.name }),
    ).toBeInTheDocument();
    expect(screen.getByTestId("channel-workbench-status")).toBeInTheDocument();
    expect(search).toHaveValue("");
  });

  it("duplicates a linked channel without claiming its original provider IDs", async () => {
    const original = {
      ...channel(),
      childIds: { claude: "original-claude", codex: "original-codex" },
    };
    vi.mocked(universalProvidersApi.getAll).mockResolvedValue({
      [original.id]: original,
    });
    render(<UniversalProviderPanel />);
    fireEvent.click(
      await screen.findByRole("button", {
        name: zh.universalProvider.duplicate,
      }),
    );
    await previewAndConfirm();
    await waitFor(() =>
      expect(universalProvidersApi.applyChange).toHaveBeenCalled(),
    );
    const saved = vi.mocked(universalProvidersApi.applyChange).mock.calls[0][0];
    expect(saved.childIds).toBeUndefined();
    expect(saved.id).not.toBe(original.id);
    expect(original.childIds).toEqual({
      claude: "original-claude",
      codex: "original-codex",
    });
  });

  it("retries by ID without sending a stale credential snapshot", async () => {
    const original = channel();
    vi.mocked(universalProvidersApi.getAll).mockResolvedValue({
      [original.id]: original,
    });
    vi.mocked(universalProvidersApi.retryClient).mockResolvedValue(complete);
    render(<UniversalProviderPanel />);
    fireEvent.click(
      await screen.findByRole("button", { name: zh.channelWorkbench.status }),
    );
    fireEvent.click(
      await screen.findByRole("button", {
        name: zh.channelWorkbench.syncSaved,
      }),
    );
    const buttons = await screen.findAllByRole("button", {
      name: zh.channelWorkbench.syncSaved,
    });
    fireEvent.click(buttons[buttons.length - 1]);
    await waitFor(() =>
      expect(universalProvidersApi.retryClient).toHaveBeenCalledWith(
        original.id,
        "codex",
      ),
    );
    expect(universalProvidersApi.save).not.toHaveBeenCalled();
  });

  it("shows scoped proxy completion and clears its timestamp when evidence becomes unknown", async () => {
    const completedAt = Date.UTC(2026, 11, 2, 6, 0);
    const onDiagnostics = vi.fn();
    const snapshot: ChannelStatus = {
      observedAt: completedAt + 100,
      proxyRunning: true,
      apps: [
        {
          app: "codex",
          providerId: "synthetic-codex",
          saved: true,
          current: false,
          sync: "notCurrent",
          takeover: false,
          evidence: { state: "completed", completedAt, transport: "sse" },
        },
        {
          app: "claude",
          providerId: "synthetic-claude",
          saved: true,
          current: false,
          sync: "notCurrent",
          takeover: false,
          evidence: {
            state: "completed",
            completedAt: completedAt + 50,
            transport: "messagesSse",
          },
        },
      ],
    };
    vi.mocked(universalProvidersApi.status).mockResolvedValueOnce(snapshot);
    render(
      <ChannelWorkbenchStatus
        provider={channel()}
        onDiagnostics={onDiagnostics}
      />,
    );
    const completion = await screen.findByText(
      zh.channelWorkbench.evidenceCompleted.sse,
    );
    const row = within(completion.closest("dd")!);
    expect(
      row.getByText(new Date(completedAt).toLocaleString("zh")),
    ).toHaveAttribute("datetime", new Date(completedAt).toISOString());
    const claudeCompletion = screen.getByText(
      zh.channelWorkbench.evidenceCompleted.messagesSse,
    );
    const claude = within(claudeCompletion.closest("section")!);
    expect(
      claudeCompletion.closest("dd")?.querySelector("time"),
    ).toHaveAttribute("datetime", new Date(completedAt + 50).toISOString());
    fireEvent.click(
      claude.getByRole("button", { name: zh.channelWorkbench.diagnostics }),
    );
    expect(onDiagnostics).toHaveBeenCalledWith("claude", true);
    const codex = within(completion.closest("section")!);
    fireEvent.click(
      codex.getByRole("button", { name: zh.channelWorkbench.diagnostics }),
    );
    expect(onDiagnostics).toHaveBeenCalledWith("codex", true);

    fireEvent.click(screen.getByRole("button", { name: zh.common.refresh }));
    await waitFor(() => expect(completion).not.toBeInTheDocument());
    expect(
      screen.getByText(zh.channelWorkbench.evidenceUnknown),
    ).toBeInTheDocument();
    expect(
      screen.queryByText(new Date(completedAt).toLocaleString("zh")),
    ).toBeNull();
    expect(claudeCompletion).not.toBeInTheDocument();
  });

  it("opens a linked shared channel directly after loading", async () => {
    vi.mocked(universalProvidersApi.getAll).mockResolvedValue({
      [channel().id]: channel(),
    });
    const consumed = vi.fn();
    render(
      <UniversalProviderPanel
        initialEditId={channel().id}
        onEditConsumed={consumed}
      />,
    );
    await waitFor(() =>
      expect(screen.getByLabelText("名称")).toHaveValue(channel().name),
    );
    expect(consumed).toHaveBeenCalledOnce();
  });
});
