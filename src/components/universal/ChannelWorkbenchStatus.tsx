import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import {
  AlertCircle,
  Check,
  ChevronDown,
  CircleHelp,
  Radio,
  Undo2,
} from "lucide-react";
import { Button } from "@/components/ui/button";
import { ConfirmDialog } from "@/components/ConfirmDialog";
import { universalProvidersApi } from "@/lib/api";
import { cn } from "@/lib/utils";
import { ChannelGenerationCheck } from "./ChannelGenerationCheck";
import { ChannelSyncUndoDialog } from "./ChannelSyncUndoDialog";
import type {
  ChannelStatus,
  SharedChannelApp,
  SharedChannelLinkApp,
  UniversalProvider,
} from "@/types";

export function ChannelWorkbenchStatus({
  provider,
  onClient,
  onDiagnostics,
  onRouting,
  onBusyChange,
  failedApps = [],
  onRetryResult,
  focusClient,
  onFocusClientSettled,
}: {
  provider: UniversalProvider;
  onClient?: (app: SharedChannelApp, id: string) => void;
  onDiagnostics: (app: SharedChannelApp, running: boolean) => void;
  onRouting?: (app: SharedChannelApp) => void;
  onBusyChange?: (busy: boolean) => void;
  failedApps?: SharedChannelApp[];
  onRetryResult?: (app: SharedChannelApp, failed: boolean) => void;
  focusClient?: { app: SharedChannelApp; trigger: HTMLButtonElement };
  onFocusClientSettled?: () => void;
}) {
  const { t, i18n } = useTranslation();
  const [status, setStatus] = useState<ChannelStatus>();
  const [error, setError] = useState(false);
  const [busy, setBusy] = useState(false);
  const [target, setTarget] = useState<{
    app: SharedChannelApp;
    failed: boolean;
  }>();
  const [undoTarget, setUndoTarget] = useState<SharedChannelLinkApp>();
  const retryTrigger = useRef<HTMLButtonElement | null>(null);
  const undoTrigger = useRef<HTMLButtonElement | null>(null);
  const refreshButton = useRef<HTMLButtonElement>(null);
  const heading = useRef<HTMLHeadingElement>(null);
  const readError = useRef<HTMLParagraphElement>(null);
  const statusSection = useRef<HTMLElement>(null);
  const statusResults = useRef<HTMLDivElement>(null);
  const [verificationBusy, setVerificationBusy] = useState(false);
  const actionOpen = !!undoTarget || !!target || verificationBusy;
  const syncActionLabel = (failed: boolean) =>
    t(failed ? "channelWorkbench.retryClient" : "channelWorkbench.syncSaved");
  useEffect(() => {
    onBusyChange?.(actionOpen);
    return () => onBusyChange?.(false);
  }, [actionOpen, onBusyChange]);
  const clientName = (app: SharedChannelApp) =>
    t(app === "claude" ? "apps.claudeCode" : `apps.${app}`);
  const formatTime = (time: number) =>
    new Date(time).toLocaleString(i18n.language);
  const generation = useRef(0);
  const refresh = useCallback(async () => {
    const request = ++generation.current;
    try {
      const next = await universalProvidersApi.status(provider.id);
      if (request !== generation.current) return;
      if (document.activeElement === readError.current) {
        refreshButton.current?.focus();
      }
      setStatus(next);
      setError(false);
    } catch {
      if (request !== generation.current) return;
      if (statusResults.current?.contains(document.activeElement)) {
        const refresh = refreshButton.current;
        (refresh && !refresh.disabled ? refresh : heading.current)?.focus();
      }
      setStatus(undefined);
      setError(true);
    }
  }, [provider.id]);
  useEffect(() => {
    setStatus(undefined);
    void refresh();
    const interval = setInterval(() => void refresh(), 5000);
    return () => {
      generation.current += 1;
      clearInterval(interval);
    };
  }, [provider, refresh]);
  useEffect(() => {
    if (!focusClient || (!status && !error)) return;
    if (document.activeElement === focusClient.trigger) {
      const target = error
        ? readError.current
        : (statusSection.current?.querySelector<HTMLHeadingElement>(
            `[data-channel-client="${focusClient.app}"] h4`,
          ) ?? heading.current);
      target?.focus({ preventScroll: true });
      target?.scrollIntoView?.({ block: "start" });
    }
    onFocusClientSettled?.();
  }, [focusClient, status, error, onFocusClientSettled]);

  const retry = async () => {
    if (!target || busy) return;
    setBusy(true);
    const app = target.app;
    try {
      const result = await universalProvidersApi.retryClient(provider.id, app);
      onRetryResult?.(app, result.failedApps.includes(app));
    } catch {
      onRetryResult?.(app, true);
    }
    await refresh();
    setBusy(false);
    setTarget(undefined);
  };
  return (
    <section
      ref={statusSection}
      className="mt-3 space-y-4 border-t border-border pt-4"
      data-testid="channel-workbench-status"
      aria-label={t("channelWorkbench.status")}
    >
      <div
        className={cn(
          "flex flex-wrap items-start justify-between gap-2",
          error && "rounded-lg border border-red-600/30 bg-red-500/5 p-3",
        )}
      >
        <div className="min-w-0 space-y-1">
          <h3
            ref={heading}
            tabIndex={-1}
            className="scroll-mt-3 rounded font-semibold focus-visible:outline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ring"
          >
            {t("channelWorkbench.status")}
          </h3>
          {status && (
            <p className="text-xs text-muted-foreground">
              {t("channelWorkbench.observed", {
                time: formatTime(status.observedAt),
              })}
            </p>
          )}
          {error && (
            <p
              ref={readError}
              role="alert"
              tabIndex={-1}
              className="scroll-mt-3 rounded text-sm text-red-800 focus-visible:outline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ring dark:text-red-200"
            >
              {t("channelWorkbench.statusError")}
            </p>
          )}
        </div>
        <Button
          ref={refreshButton}
          variant="outline"
          size="sm"
          disabled={busy || actionOpen}
          onClick={() => void refresh()}
        >
          {t(error ? "channelWorkbench.retryStatus" : "common.refresh")}
        </Button>
      </div>
      {!error && !status && (
        <p role="status" className="text-sm">
          {t("common.loading")}
        </p>
      )}
      {status && (
        <div ref={statusResults} className="space-y-4">
          <div className="flex flex-wrap items-center gap-x-3 gap-y-1 rounded-lg bg-muted/60 px-3 py-2 text-xs">
            <span className="inline-flex items-center gap-2 font-medium">
              <Radio className="h-4 w-4" aria-hidden="true" />
              {t("channelWorkbench.proxy")}
            </span>
            <span className="text-muted-foreground">
              {t(
                status.proxyRunning
                  ? "channelWorkbench.running"
                  : "channelWorkbench.stopped",
              )}
            </span>
          </div>
          <div className="grid items-start gap-3 md:grid-cols-2">
            {status.apps.map((item) => {
              const failed = failedApps.includes(item.app);
              const undo = item.syncUndo;
              const restored = undo?.state === "restored";
              const drifted = item.sync === "drifted" && !restored;
              const attention = failed || drifted || undo?.state === "conflict";
              const synchronized =
                item.sync === "matched" || item.sync === "restoreReady";
              const undoApp =
                item.app === "claude" || item.app === "codex"
                  ? item.app
                  : undefined;
              const Indicator = attention
                ? AlertCircle
                : restored
                  ? Undo2
                  : synchronized
                    ? Check
                    : CircleHelp;
              const name = clientName(item.app);
              const syncLabel = failed
                ? t("channelWorkbench.syncFailedLabel")
                : restored
                  ? t("channelSyncUndo.restored")
                  : t(`channelWorkbench.syncStates.${item.sync}`);
              return (
                <section
                  key={item.app}
                  aria-label={name}
                  className={cn(
                    "min-w-0 space-y-3 rounded-lg border border-l-4 border-border bg-background p-3 sm:p-4",
                    attention
                      ? "border-l-amber-500"
                      : restored
                        ? "border-l-primary"
                        : synchronized
                          ? "border-l-emerald-500"
                          : "border-l-border",
                  )}
                  data-channel-client={item.app}
                >
                  <div className="space-y-1.5">
                    <h4
                      tabIndex={-1}
                      className="scroll-mt-4 rounded font-semibold focus-visible:outline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ring"
                    >
                      {name}
                    </h4>
                    <p
                      aria-live="polite"
                      className={cn(
                        "flex items-start gap-2 text-sm font-medium",
                        attention
                          ? "text-amber-800 dark:text-amber-200"
                          : synchronized && !restored
                            ? "text-emerald-800 dark:text-emerald-200"
                            : "text-foreground",
                      )}
                    >
                      <Indicator
                        className="mt-0.5 h-4 w-4 shrink-0"
                        aria-hidden="true"
                      />
                      <span>{syncLabel}</span>
                    </p>
                  </div>
                  {(failed || drifted) && (
                    <p
                      role="alert"
                      className="text-sm text-red-700 dark:text-red-300"
                    >
                      {t(
                        failed
                          ? "channelWorkbench.syncError"
                          : "channelWorkbench.driftHint",
                      )}
                    </p>
                  )}
                  <dl className="space-y-1.5 text-xs">
                    {[
                      [
                        "stored",
                        t(
                          item.saved
                            ? "channelWorkbench.saved"
                            : "channelWorkbench.missing",
                        ),
                      ],
                      [
                        "takeover",
                        t(
                          item.takeover === null
                            ? "channelWorkbench.unknown"
                            : item.takeover
                              ? "channelWorkbench.takenOver"
                              : "channelWorkbench.direct",
                        ),
                      ],
                    ].map(([label, value]) => (
                      <div
                        key={label}
                        className="grid gap-x-3 sm:grid-cols-[7rem_minmax(0,1fr)]"
                      >
                        <dt className="text-muted-foreground">
                          {t(`channelWorkbench.${label}`)}
                        </dt>
                        <dd className="break-words">{value}</dd>
                      </div>
                    ))}
                  </dl>
                  {restored && (
                    <p
                      data-testid="channel-sync-undone"
                      role="status"
                      className="text-xs text-muted-foreground"
                    >
                      {t("channelSyncUndo.restoredAt", {
                        time: formatTime(undo.restoredAt),
                      })}
                    </p>
                  )}
                  {undo?.state === "conflict" && (
                    <p
                      data-testid="channel-sync-undo-conflict"
                      className="text-sm text-amber-800 dark:text-amber-200"
                    >
                      {t("channelSyncUndo.blocked")}
                    </p>
                  )}
                  <div className="flex flex-wrap gap-2 border-t border-border pt-3">
                    {item.current && (
                      <Button
                        variant={
                          failed || drifted || restored ? "outline" : "ghost"
                        }
                        size="sm"
                        className="h-auto min-h-8 max-w-full whitespace-normal text-left"
                        disabled={busy || actionOpen}
                        data-testid="channel-sync-retry"
                        onClick={(event) => {
                          retryTrigger.current = event.currentTarget;
                          setTarget({ app: item.app, failed });
                        }}
                      >
                        {syncActionLabel(failed)}
                      </Button>
                    )}
                    {undo?.state === "available" && undoApp && (
                      <Button
                        variant="outline"
                        size="sm"
                        className="h-auto min-h-8 max-w-full whitespace-normal"
                        disabled={busy || actionOpen}
                        data-testid="channel-sync-undo-open"
                        onClick={(event) => {
                          undoTrigger.current = event.currentTarget;
                          setUndoTarget(undoApp);
                        }}
                      >
                        <Undo2
                          className="h-4 w-4 shrink-0"
                          aria-hidden="true"
                        />
                        {t("channelSyncUndo.open")}
                      </Button>
                    )}
                    {onClient && (
                      <Button
                        variant="outline"
                        size="sm"
                        disabled={busy || actionOpen}
                        onClick={() => onClient(item.app, item.providerId)}
                      >
                        {t("channelWorkbench.openClient")}
                      </Button>
                    )}
                    {onRouting && (
                      <Button
                        variant="ghost"
                        size="sm"
                        disabled={busy || actionOpen}
                        onClick={() => onRouting(item.app)}
                      >
                        {t("channelWorkbench.openRouting")}
                      </Button>
                    )}
                    <Button
                      variant="ghost"
                      size="sm"
                      disabled={busy || actionOpen}
                      onClick={() =>
                        onDiagnostics(item.app, status.proxyRunning)
                      }
                    >
                      {t("channelWorkbench.diagnostics")}
                    </Button>
                  </div>
                  <dl
                    className="rounded-md bg-muted/60 px-3 py-2 text-xs"
                    data-testid="channel-proxy-evidence"
                  >
                    <dt className="font-medium text-muted-foreground">
                      {t("channelWorkbench.evidence")}
                    </dt>
                    <dd className="mt-1 break-words" aria-live="polite">
                      {item.evidence.state === "completed" ? (
                        <>
                          <span className="block font-medium">
                            {t(
                              `channelWorkbench.evidenceCompleted.${item.evidence.transport}`,
                            )}
                          </span>
                          <time
                            className="mt-0.5 block text-muted-foreground"
                            dateTime={new Date(
                              item.evidence.completedAt,
                            ).toISOString()}
                          >
                            {formatTime(item.evidence.completedAt)}
                          </time>
                        </>
                      ) : (
                        t("channelWorkbench.evidenceUnknown")
                      )}
                    </dd>
                  </dl>
                  {undoApp && (
                    <details
                      data-testid="channel-generation-checks"
                      className="group rounded-md border border-border"
                    >
                      <summary className="flex min-h-8 cursor-pointer list-none items-center gap-2 rounded-md px-3 py-1.5 text-xs font-medium focus-visible:outline focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-ring [&::-webkit-details-marker]:hidden">
                        <ChevronDown
                          className="h-4 w-4 shrink-0 -rotate-90 group-open:rotate-0"
                          aria-hidden="true"
                        />
                        {t("channelWorkbench.generationChecks")}
                      </summary>
                      <div className="space-y-3 px-3 pb-3">
                        <ChannelGenerationCheck
                          channelId={provider.id}
                          app={item.app}
                          evidence={item.generation}
                          disabled={busy || actionOpen}
                          onRefresh={refresh}
                          onBusyChange={setVerificationBusy}
                        />
                        {item.app === "codex" && (
                          <ChannelGenerationCheck
                            channelId={provider.id}
                            app={item.app}
                            mode="stream"
                            evidence={item.streamGeneration}
                            disabled={busy || actionOpen}
                            onRefresh={refresh}
                            onBusyChange={setVerificationBusy}
                          />
                        )}
                      </div>
                    </details>
                  )}
                </section>
              );
            })}
          </div>
        </div>
      )}
      <ConfirmDialog
        variant="info"
        isOpen={!!target}
        title={syncActionLabel(target?.failed ?? false)}
        message={t("channelWorkbench.retryScope", {
          app: target ? clientName(target.app) : "",
        })}
        confirmText={syncActionLabel(target?.failed ?? false)}
        pending={busy}
        onCloseAutoFocus={() =>
          (retryTrigger.current?.isConnected
            ? retryTrigger.current
            : refreshButton.current
          )?.focus()
        }
        onConfirm={() => void retry()}
        onCancel={() => {
          if (!busy) setTarget(undefined);
        }}
      />
      {undoTarget && (
        <ChannelSyncUndoDialog
          id={provider.id}
          app={undoTarget}
          appLabel={clientName(undoTarget)}
          onClose={() => setUndoTarget(undefined)}
          onRefresh={refresh}
          onRestored={() => {
            onRetryResult?.(undoTarget, false);
            setUndoTarget(undefined);
          }}
          onReturnFocus={() => {
            const trigger = undoTrigger.current;
            const retry =
              statusSection.current?.querySelector<HTMLButtonElement>(
                `[data-channel-client="${undoTarget}"] [data-testid="channel-sync-retry"]`,
              );
            (trigger?.isConnected
              ? trigger
              : (retry ?? refreshButton.current)
            )?.focus();
          }}
        />
      )}
    </section>
  );
}
