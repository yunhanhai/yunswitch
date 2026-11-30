import { QueryClientProvider } from "@tanstack/react-query";
import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import i18n from "i18next";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { RequestDiagnosticsPanel } from "@/components/proxy/RequestDiagnosticsPanel";
import { proxyApi } from "@/lib/api/proxy";
import { copyText } from "@/lib/clipboard";
import zh from "@/i18n/locales/zh.json";
import type {
  RequestBudget,
  RequestDetail,
  RequestSummary,
} from "@/types/requestDiagnostics";
import { createTestQueryClient } from "../utils/testQueryClient";

vi.mock("@/lib/clipboard", () => ({ copyText: vi.fn() }));

const cooling: RequestSummary = {
  id: "cooling-request-local-id",
  appType: "codex",
  startedAtMs: Date.UTC(2026, 0, 1),
  elapsedMs: 1500,
  attempts: 1,
  current: {
    phase: "coolingDown",
    providerRef: "p-ab12",
    model: "m-2345",
    offsetMs: 500,
    elapsedMs: 1000,
    plannedWaitMs: 5000,
    recoveryBudgetRemainingMs: 8000,
    reason: "sharedCooldown",
    attempt: 1,
  },
};
const queued: RequestSummary = {
  ...cooling,
  id: "queued-request-local-id",
  current: {
    ...cooling.current,
    phase: "recoveryQueued",
    reason: "recoveryPermit",
    plannedWaitMs: undefined,
    waitLimitMs: 7200,
  },
};
const completed: RequestSummary = {
  ...cooling,
  id: "completed-request-local-id",
  appType: "gemini",
  current: {
    phase: "failed",
    offsetMs: 1500,
    elapsedMs: 0,
    attempt: 1,
    error: { class: "rateLimited", httpStatus: 429 },
  },
};
const budget: RequestBudget = {
  firstByte: { milliseconds: 3000, source: "application" },
  idle: { milliseconds: 7000, source: "providerOverride" },
  recovery: { milliseconds: 9000, source: "carriedRecovery" },
  providerAttemptLimit: 2,
  sameProviderRetryLimit: 1,
  rateLimitRetryEnabled: true,
  rateLimitWaitLimitMs: 5000,
};

describe("request diagnostics", () => {
  beforeEach(() => {
    i18n.addResourceBundle("zh", "translation", {
      proxy: { requestDiagnostics: zh.proxy.requestDiagnostics },
    });
  });

  it("keeps concurrent waits visible with distinct reasons and filters by application", async () => {
    vi.spyOn(proxyApi, "getRequestDiagnostics").mockResolvedValue({
      active: [cooling, queued],
      recent: [completed],
      untrackedActive: 0,
    });
    const user = userEvent.setup();
    render(
      <QueryClientProvider client={createTestQueryClient()}>
        <RequestDiagnosticsPanel running />
      </QueryClientProvider>,
    );

    const active = await screen.findByRole("heading", { name: "活跃请求 · 2" });
    const section = within(active.parentElement!);
    expect(section.getByText("等待 429 冷却")).toBeVisible();
    expect(section.getByText("排队等待恢复许可")).toBeVisible();
    expect(section.getByText(/计划等待/)).toBeVisible();
    expect(section.getAllByText(/输出前预算剩余/).length).toBeGreaterThan(0);
    expect(section.getByText(/排队上限/)).toBeVisible();
    expect(section.getAllByText(/实际耗时/)).toHaveLength(2);
    expect(screen.getByText(/HTTP 429/)).toBeVisible();

    await user.selectOptions(screen.getByRole("combobox"), "gemini");
    expect(screen.getByText("该应用暂无活跃请求。")).toBeVisible();
    expect(screen.getByText("已失败")).toBeVisible();
  });

  it("shows a stopped request and copies only the redacted diagnostic record", async () => {
    const current = {
      phase: "cancelled",
      attempt: 1,
      offsetMs: 2000,
      elapsedMs: 0,
      reason: "proxyStopped",
      providerRef: "p-ab12",
      model: "m-2345",
    } as const;
    const stopped: RequestDetail = {
      ...cooling,
      current,
      steps: [cooling.current, current],
      omittedSteps: 0,
    };
    vi.spyOn(proxyApi, "getRequestDiagnostics").mockResolvedValue({
      active: [],
      recent: [stopped],
      untrackedActive: 0,
    });
    vi.spyOn(proxyApi, "getRequestDiagnosticDetail").mockResolvedValue(stopped);
    vi.spyOn(proxyApi, "getRequestDiagnosticProviderLabels").mockResolvedValue({
      "p-ab12": "Private local provider label",
    });
    vi.mocked(copyText).mockResolvedValue(undefined);
    const user = userEvent.setup();
    render(
      <QueryClientProvider client={createTestQueryClient()}>
        <RequestDiagnosticsPanel running={false} />
      </QueryClientProvider>,
    );

    await user.click(await screen.findByRole("button", { name: /已取消/ }));
    expect(await screen.findByText(stopped.id)).toBeVisible();
    expect(screen.getByText(/密钥、请求和响应正文/)).toBeVisible();
    expect(proxyApi.getRequestDiagnosticProviderLabels).not.toHaveBeenCalled();
    await user.click(
      screen.getByRole("button", { name: "显示本机供应商名称" }),
    );
    expect(
      (await screen.findAllByText(/Private local provider label/)).length,
    ).toBeGreaterThan(0);
    await user.click(screen.getByRole("button", { name: "复制脱敏摘要" }));
    await waitFor(() => expect(copyText).toHaveBeenCalledOnce());
    const exported = vi.mocked(copyText).mock.calls[0][0];
    expect(JSON.parse(exported)).toEqual({ schemaVersion: 1, ...stopped });
    expect(exported).not.toContain("Private local provider label");
  });

  it("distinguishes unconfirmed outcomes and preserves the safe reason when copied", async () => {
    const current = {
      phase: "unconfirmed",
      reason: "observationLimit",
      attempt: 1,
      offsetMs: 1500,
      elapsedMs: 0,
    } as const;
    const detail: RequestDetail = {
      ...completed,
      current,
      steps: [current],
      omittedSteps: 0,
    };
    vi.spyOn(proxyApi, "getRequestDiagnostics").mockResolvedValue({
      active: [],
      recent: [detail],
      untrackedActive: 0,
    });
    vi.spyOn(proxyApi, "getRequestDiagnosticDetail").mockResolvedValue(detail);
    vi.mocked(copyText).mockResolvedValue(undefined);
    const user = userEvent.setup();
    render(
      <QueryClientProvider client={createTestQueryClient()}>
        <RequestDiagnosticsPanel running={false} />
      </QueryClientProvider>,
    );

    await user.click(await screen.findByRole("button", { name: /结果未确认/ }));
    expect(
      (await screen.findAllByText("响应超出观察上限，无法确认完整结果")).length,
    ).toBeGreaterThan(0);
    expect(screen.queryByText("已成功")).not.toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "复制脱敏摘要" }));
    await waitFor(() => expect(copyText).toHaveBeenCalledOnce());
    expect(JSON.parse(vi.mocked(copyText).mock.calls[0][0])).toEqual({
      schemaVersion: 1,
      ...detail,
    });
  });

  it("keeps concurrent budgets independent and only shows them after expansion", async () => {
    const first: RequestDetail = {
      ...cooling,
      current: { ...cooling.current, budget },
      steps: [{ ...cooling.current, budget }],
      omittedSteps: 0,
    };
    const secondBudget: RequestBudget = {
      nonStreaming: { milliseconds: 11000, source: "providerOverride" },
      providerAttemptLimit: 1,
      sameProviderRetryLimit: 0,
      rateLimitRetryEnabled: false,
      rateLimitWaitLimitMs: 1000,
    };
    const second: RequestDetail = {
      ...queued,
      current: { ...queued.current, budget: secondBudget },
      steps: [{ ...queued.current, budget: secondBudget }],
      omittedSteps: 0,
    };
    vi.spyOn(proxyApi, "getRequestDiagnostics").mockResolvedValue({
      active: [first, second],
      recent: [],
      untrackedActive: 0,
    });
    vi.spyOn(proxyApi, "getRequestDiagnosticDetail").mockImplementation(
      async (id) => (id === first.id ? first : second),
    );
    const user = userEvent.setup();
    render(
      <QueryClientProvider client={createTestQueryClient()}>
        <RequestDiagnosticsPanel running />
      </QueryClientProvider>,
    );

    const firstButton = await screen.findByRole("button", {
      name: /等待 429 冷却/,
    });
    expect(screen.queryByText("此步骤生效预算")).not.toBeInTheDocument();
    await user.click(firstButton);
    expect(await screen.findByText("此步骤生效预算")).toBeVisible();
    expect(
      screen.getByText("首段响应等待上限").parentElement,
    ).toHaveTextContent(/3秒.*应用设置/);
    expect(screen.getByText("流输出空闲上限").parentElement).toHaveTextContent(
      /7秒.*供应商覆盖/,
    );
    expect(screen.getByText(/沿用此前尝试的总期限/)).toBeVisible();
    expect(screen.getByText(/最多尝试 2 家供应商/)).toBeVisible();
    expect(screen.getByText(/传输层与客户端仍可能有自己的超时/)).toBeVisible();

    await user.click(screen.getByRole("button", { name: /排队等待恢复许可/ }));
    expect(await screen.findByText("非流式响应阶段上限")).toBeVisible();
    expect(
      screen.getByText("非流式响应阶段上限").parentElement,
    ).toHaveTextContent(/11秒.*供应商覆盖/);
    expect(screen.queryByText("首段响应等待上限")).not.toBeInTheDocument();
    expect(screen.queryByText(/沿用此前尝试的总期限/)).not.toBeInTheDocument();
    expect(screen.getByText(/429 等待重试未启用/)).toBeVisible();
  });

  it("distinguishes a disabled stage from a record without a budget", async () => {
    const recorded: RequestDetail = {
      ...completed,
      current: completed.current,
      steps: [
        {
          ...completed.current,
          budget: {
            ...budget,
            firstByte: undefined,
            idle: undefined,
            recovery: undefined,
            nonStreaming: { milliseconds: 0, source: "disabled" },
          },
        },
      ],
      omittedSteps: 0,
    };
    const legacy: RequestDetail = {
      ...completed,
      id: "legacy-record",
      appType: "codex",
      steps: [completed.current],
      omittedSteps: 0,
    };
    vi.spyOn(proxyApi, "getRequestDiagnostics").mockResolvedValue({
      active: [],
      recent: [recorded, legacy],
      untrackedActive: 0,
    });
    vi.spyOn(proxyApi, "getRequestDiagnosticDetail").mockImplementation(
      async (id) => (id === recorded.id ? recorded : legacy),
    );
    const user = userEvent.setup();
    render(
      <QueryClientProvider client={createTestQueryClient()}>
        <RequestDiagnosticsPanel running={false} />
      </QueryClientProvider>,
    );
    await user.click(await screen.findByRole("button", { name: /Gemini/ }));
    expect(await screen.findByText("未启用此阶段限制")).toBeVisible();
    expect(
      screen.queryByText(/此记录尚未取得生效预算/),
    ).not.toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: /Codex/ }));
    expect(await screen.findByText(/此记录尚未取得生效预算/)).toBeVisible();
    expect(screen.queryByText("未启用此阶段限制")).not.toBeInTheDocument();
  });

  it("explains a delivery boundary alongside the safe error and copies the budget", async () => {
    const current: RequestDetail["current"] = {
      ...completed.current,
      providerRef: "p-ab12",
      error: { class: "responseInterrupted" },
      recoveryStopReason: "responseCommitted",
      budget,
    };
    const detail: RequestDetail = {
      ...completed,
      current,
      steps: [current],
      omittedSteps: 0,
    };
    vi.spyOn(proxyApi, "getRequestDiagnostics").mockResolvedValue({
      active: [],
      recent: [detail],
      untrackedActive: 0,
    });
    vi.spyOn(proxyApi, "getRequestDiagnosticDetail").mockResolvedValue(detail);
    vi.spyOn(proxyApi, "getRequestDiagnosticProviderLabels").mockResolvedValue({
      "p-ab12": "Private local provider label",
    });
    vi.mocked(copyText).mockResolvedValue(undefined);
    const user = userEvent.setup();
    render(
      <QueryClientProvider client={createTestQueryClient()}>
        <RequestDiagnosticsPanel running={false} />
      </QueryClientProvider>,
    );
    await user.click(await screen.findByRole("button", { name: /已失败/ }));
    expect(
      await screen.findByText(/响应已开始交付，避免重复请求/),
    ).toBeVisible();
    expect(
      screen.getAllByText(
        zh.proxy.requestDiagnostics.errors.responseInterrupted,
      ).length,
    ).toBeGreaterThan(0);
    expect(
      screen.getByText(/实际预算及来源、停止恢复原因和错误分类/),
    ).toBeVisible();
    await user.click(
      screen.getByRole("button", { name: "显示本机供应商名称" }),
    );
    expect(
      (await screen.findAllByText(/Private local provider label/)).length,
    ).toBeGreaterThan(0);
    await user.click(screen.getByRole("button", { name: "复制脱敏摘要" }));
    await waitFor(() => expect(copyText).toHaveBeenCalledOnce());
    const exported = vi.mocked(copyText).mock.calls[0][0];
    expect(JSON.parse(exported)).toEqual({ schemaVersion: 1, ...detail });
    expect(exported).not.toContain("Private local provider label");
  });

  it("does not present a successful request as stopped recovery", async () => {
    const current: RequestDetail["current"] = {
      ...completed.current,
      phase: "succeeded",
      recoveryStopReason: "responseCommitted",
      error: undefined,
    };
    const detail: RequestDetail = {
      ...completed,
      current,
      steps: [current],
      omittedSteps: 0,
    };
    vi.spyOn(proxyApi, "getRequestDiagnostics").mockResolvedValue({
      active: [],
      recent: [detail],
      untrackedActive: 0,
    });
    vi.spyOn(proxyApi, "getRequestDiagnosticDetail").mockResolvedValue(detail);
    const user = userEvent.setup();
    render(
      <QueryClientProvider client={createTestQueryClient()}>
        <RequestDiagnosticsPanel running={false} />
      </QueryClientProvider>,
    );
    await user.click(await screen.findByRole("button", { name: /已成功/ }));
    expect(await screen.findByText(detail.id)).toBeVisible();
    expect(screen.queryByText("停止恢复：")).not.toBeInTheDocument();
  });
});
