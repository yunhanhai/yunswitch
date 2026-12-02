import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import i18n from "i18next";
import zh from "@/i18n/locales/zh.json";
import { ChannelGenerationCheck } from "@/components/universal/ChannelGenerationCheck";
import { universalProvidersApi } from "@/lib/api";
import type {
  GenerationPlan,
  VerificationResult,
  VerificationEvidence,
} from "@/types";

vi.mock("@/lib/api", () => ({
  universalProvidersApi: {
    previewGeneration: vi.fn(),
    runGeneration: vi.fn(),
    cancelGeneration: vi.fn(),
  },
}));
const plan = (): GenerationPlan => ({
  id: "synthetic-confirmation",
  app: "codex",
  protocol: "openai_responses",
  model: "synthetic-model",
  origin: "http://127.0.0.1:18888",
  prompt: "Reply with exactly YUNSWITCH_OK.",
  maxOutputTokens: 64,
  timeoutSeconds: 30,
  expiresAt: Date.now() + 300000,
});
const result: VerificationResult = {
  id: "synthetic-confirmation",
  app: "codex",
  protocol: "openai_responses",
  model: "synthetic-model",
  startedAt: Date.UTC(2026, 11, 1),
  finishedAt: Date.UTC(2026, 11, 1) + 500,
  elapsedMs: 500,
  outcome: "succeeded",
  httpStatus: 200,
};
beforeEach(() => {
  i18n.addResourceBundle("zh", "translation", zh, true, true);
  vi.mocked(universalProvidersApi.previewGeneration).mockImplementation(
    async () => plan(),
  );
  vi.mocked(universalProvidersApi.runGeneration).mockResolvedValue(result);
  vi.mocked(universalProvidersApi.cancelGeneration).mockResolvedValue();
});
function start(evidence?: VerificationEvidence, mode?: "stream") {
  const refresh = vi.fn().mockResolvedValue(undefined);
  const busy = vi.fn();
  const props = {
    channelId: "synthetic-channel",
    app: "codex",
    evidence,
    onRefresh: refresh,
    onBusyChange: busy,
    mode,
  };
  return {
    ...render(<ChannelGenerationCheck {...props} />),
    refresh,
    busy,
    props,
  };
}
async function prepare() {
  fireEvent.click(screen.getByTestId("generation-prepare-codex"));
  await screen.findByTestId("generation-send");
}
describe("explicit channel generation check", () => {
  it("prepares without sending, discloses content and charges, and cancels without a request", async () => {
    start();
    await prepare();
    expect(universalProvidersApi.previewGeneration).toHaveBeenCalledWith(
      "synthetic-channel",
      "codex",
    );
    expect(universalProvidersApi.runGeneration).not.toHaveBeenCalled();
    expect(screen.getByText(plan().prompt)).toBeInTheDocument();
    expect(screen.getByText(zh.channelGeneration.cost)).toBeInTheDocument();
    expect(screen.getByText(zh.channelGeneration.privacy)).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "取消" }));
    await waitFor(() =>
      expect(universalProvidersApi.cancelGeneration).toHaveBeenCalledWith(
        plan().id,
      ),
    );
    expect(universalProvidersApi.runGeneration).not.toHaveBeenCalled();
  });
  it("sends once only after confirmation and cancels an active local wait", async () => {
    let finish!: (r: VerificationResult) => void;
    vi.mocked(universalProvidersApi.runGeneration).mockImplementation(
      () => new Promise((done) => (finish = done)),
    );
    const { refresh } = start();
    await prepare();
    const send = screen.getByTestId("generation-send");
    fireEvent.click(send);
    fireEvent.click(send);
    expect(universalProvidersApi.runGeneration).toHaveBeenCalledTimes(1);
    fireEvent.keyDown(document, { key: "Escape" });
    expect(screen.getByRole("dialog")).toBeInTheDocument();
    fireEvent.click(
      screen.getByRole("button", {
        name: zh.channelGeneration.cancel,
      }),
    );
    await waitFor(() =>
      expect(universalProvidersApi.cancelGeneration).toHaveBeenCalledWith(
        plan().id,
      ),
    );
    await act(async () => finish({ ...result, outcome: "cancelled" }));
    expect(refresh).toHaveBeenCalledOnce();
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
  });
  it("keeps raw errors out of the interface and requires a new confirmation", async () => {
    vi.mocked(universalProvidersApi.runGeneration).mockRejectedValueOnce(
      new Error("Authorization fake-secret raw-upstream-body"),
    );
    start();
    await prepare();
    fireEvent.click(screen.getByTestId("generation-send"));
    await screen.findByRole("alert");
    expect(screen.getByRole("alert")).toHaveTextContent(
      zh.channelGeneration.runError,
    );
    expect(document.body).not.toHaveTextContent("fake-secret");
    expect(screen.queryByTestId("generation-send")).not.toBeInTheDocument();
  });
  it("shows stale evidence without claiming current success or broad compatibility", () => {
    start({
      state: "stale",
      available: true,
      reason: "configurationChanged",
      result,
    });
    expect(
      screen.getByText(new RegExp(zh.channelGeneration.states.stale)),
    ).toBeInTheDocument();
    expect(screen.getByText(zh.channelGeneration.scope)).toBeInTheDocument();
    expect(
      document.querySelector("[data-generation-state=stale]"),
    ).toHaveTextContent("synthetic-model");
  });
  it("prevents sends after the confirmation deadline", async () => {
    vi.mocked(universalProvidersApi.previewGeneration).mockResolvedValue({
      ...plan(),
      expiresAt: Date.now() - 1,
    });
    start();
    await prepare();
    await waitFor(() =>
      expect(screen.getByTestId("generation-send")).toBeDisabled(),
    );
    fireEvent.click(screen.getByTestId("generation-send"));
    expect(universalProvidersApi.runGeneration).not.toHaveBeenCalled();
  });
  it("discards late preparation after closing and marks unsupported scopes", async () => {
    let finish!: (p: GenerationPlan) => void;
    vi.mocked(universalProvidersApi.previewGeneration).mockImplementation(
      () => new Promise((done) => (finish = done)),
    );
    const { rerender, props } = start();
    fireEvent.click(screen.getByTestId("generation-prepare-codex"));
    fireEvent.click(screen.getByRole("button", { name: "取消" }));
    await act(async () => finish(plan()));
    expect(universalProvidersApi.cancelGeneration).toHaveBeenCalledWith(
      plan().id,
    );
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    rerender(
      <ChannelGenerationCheck
        {...props}
        evidence={{
          state: "unknown",
          available: false,
          reason: "unsupported",
          result: null,
        }}
      />,
    );
    expect(screen.getByTestId("generation-prepare-codex")).toBeDisabled();
    expect(
      screen.getByText(zh.channelGeneration.unsupported),
    ).toBeInTheDocument();
  });
  it("binds streaming confirmation to its mode and preserves first text after cancellation", async () => {
    vi.mocked(universalProvidersApi.previewGeneration).mockResolvedValue({
      ...plan(),
      mode: "stream",
    });
    let finish!: (r: VerificationResult) => void;
    vi.mocked(universalProvidersApi.runGeneration).mockImplementation(
      () =>
        new Promise((done) => {
          finish = done;
        }),
    );
    const { rerender, props } = start(undefined, "stream");
    fireEvent.click(screen.getByTestId("generation-prepare-codex-stream"));
    await screen.findByTestId("generation-send");
    expect(universalProvidersApi.previewGeneration).toHaveBeenCalledWith(
      "synthetic-channel",
      "codex",
      "stream",
    );
    expect(
      screen.getByText(zh.channelGeneration.streamScope),
    ).toBeInTheDocument();
    expect(universalProvidersApi.runGeneration).not.toHaveBeenCalled();
    fireEvent.click(screen.getByTestId("generation-send"));
    rerender(
      <ChannelGenerationCheck
        {...props}
        evidence={{
          state: "running",
          available: true,
          reason: null,
          result: null,
          progress: { firstTextMs: 42, terminal: null },
        }}
      />,
    );
    expect(
      screen.getByText(
        zh.channelGeneration.observedTextWaiting.replace("{{ms}}", "42"),
      ),
    ).toBeInTheDocument();
    fireEvent.click(
      screen.getByRole("button", { name: zh.channelGeneration.cancel }),
    );
    await act(async () =>
      finish({
        ...result,
        mode: "stream",
        outcome: "cancelled",
        httpStatus: null,
        stream: { firstTextMs: 42, terminal: null },
      }),
    );
    rerender(
      <ChannelGenerationCheck
        {...props}
        evidence={{
          state: "current",
          available: true,
          reason: null,
          result: {
            ...result,
            mode: "stream",
            outcome: "cancelled",
            httpStatus: null,
            stream: { firstTextMs: 42, terminal: null },
          },
        }}
      />,
    );
    expect(
      screen.getByTestId("generation-stream-observation"),
    ).toHaveTextContent("42");
    expect(
      screen.getByText(new RegExp(zh.channelGeneration.outcomes.cancelled)),
    ).toBeInTheDocument();
    expect(universalProvidersApi.runGeneration).toHaveBeenCalledOnce();
  });
  it("rejects a plan for a different verification scope without sending", async () => {
    start(undefined, "stream");
    fireEvent.click(screen.getByTestId("generation-prepare-codex-stream"));
    await screen.findByRole("alert");
    expect(universalProvidersApi.cancelGeneration).toHaveBeenCalledWith(
      plan().id,
    );
    expect(universalProvidersApi.runGeneration).not.toHaveBeenCalled();
    expect(screen.queryByTestId("generation-send")).not.toBeInTheDocument();
  });
});
