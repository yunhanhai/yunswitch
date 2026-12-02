import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { Button } from "@/components/ui/button";
import { ConfirmDialog } from "@/components/ConfirmDialog";
import { universalProvidersApi } from "@/lib/api";
import { ChannelGenerationCheck } from "./ChannelGenerationCheck";
import type {
  ChannelStatus,
  SharedChannelApp,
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
}: {
  provider: UniversalProvider;
  onClient?: (app: SharedChannelApp, id: string) => void;
  onDiagnostics: (app: SharedChannelApp, running: boolean) => void;
  onRouting?: (app: SharedChannelApp) => void;
  onBusyChange?: (busy: boolean) => void;
  failedApps?: SharedChannelApp[];
  onRetryResult?: (app: SharedChannelApp, failed: boolean) => void;
}) {
  const { t, i18n } = useTranslation();
  const [status, setStatus] = useState<ChannelStatus>();
  const [error, setError] = useState(false);
  const [busy, setBusy] = useState(false);
  const [target, setTarget] = useState<SharedChannelApp>();
  const retryTrigger = useRef<HTMLButtonElement | null>(null);
  const refreshButton = useRef<HTMLButtonElement>(null);
  const [verificationBusy, setVerificationBusy] = useState(false);
  const handleBusy = useCallback(
    (active: boolean) => {
      setVerificationBusy(active);
      onBusyChange?.(active);
    },
    [onBusyChange],
  );
  const generation = useRef(0);
  const refresh = useCallback(async () => {
    const request = ++generation.current;
    try {
      const next = await universalProvidersApi.status(provider.id);
      if (request !== generation.current) return;
      setStatus(next);
      setError(false);
    } catch {
      if (request !== generation.current) return;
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
  const retry = async () => {
    if (!target || busy) return;
    setBusy(true);
    const app = target;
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
      className="space-y-4 border-t pt-4"
      data-testid="channel-workbench-status"
      aria-label={t("channelWorkbench.status")}
    >
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h3 className="font-semibold">{t("channelWorkbench.status")}</h3>
        <Button
          ref={refreshButton}
          variant="outline"
          size="sm"
          disabled={busy}
          onClick={() => void refresh()}
        >
          {t("common.refresh")}
        </Button>
      </div>
      {error ? (
        <p role="alert" className="text-sm text-red-700 dark:text-red-300">
          {t("channelWorkbench.statusError")}
        </p>
      ) : !status ? (
        <p role="status" className="text-sm">
          {t("common.loading")}
        </p>
      ) : (
        <>
          <p className="text-xs text-muted-foreground">
            {t("channelWorkbench.observed", {
              time: new Date(status.observedAt).toLocaleString(i18n.language),
            })}
          </p>
          <p className="text-sm">
            {t("channelWorkbench.proxy")}:{" "}
            {t(
              status.proxyRunning
                ? "channelWorkbench.running"
                : "channelWorkbench.stopped",
            )}
          </p>
          <div className="grid gap-5 md:grid-cols-2">
            {status.apps.map((item) => (
              <section
                key={item.app}
                className="min-w-0 space-y-3"
                data-channel-client={item.app}
              >
                <h4 className="font-semibold">{t(`apps.${item.app}`)}</h4>
                {(failedApps.includes(item.app) || item.sync === "drifted") && (
                  <p
                    role="alert"
                    className="text-sm text-red-700 dark:text-red-300"
                  >
                    {t(
                      failedApps.includes(item.app)
                        ? "channelWorkbench.syncError"
                        : "channelWorkbench.driftHint",
                    )}
                  </p>
                )}
                <dl className="space-y-2 text-sm">
                  {[
                    [
                      "stored",
                      t(
                        item.saved
                          ? "channelWorkbench.saved"
                          : "channelWorkbench.missing",
                      ),
                    ],
                    ["sync", t(`channelWorkbench.syncStates.${item.sync}`)],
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
                  <div
                    className="grid gap-x-3 sm:grid-cols-[7rem_minmax(0,1fr)]"
                    data-testid="channel-proxy-evidence"
                  >
                    <dt className="text-muted-foreground">
                      {t("channelWorkbench.evidence")}
                    </dt>
                    <dd className="break-words" aria-live="polite">
                      {item.evidence.state === "completed" ? (
                        <>
                          <span className="block font-medium">
                            {t(
                              `channelWorkbench.evidenceCompleted.${item.evidence.transport}`,
                            )}
                          </span>
                          <time
                            className="mt-0.5 block text-xs text-muted-foreground"
                            dateTime={new Date(
                              item.evidence.completedAt,
                            ).toISOString()}
                          >
                            {new Date(item.evidence.completedAt).toLocaleString(
                              i18n.language,
                            )}
                          </time>
                        </>
                      ) : (
                        t("channelWorkbench.evidenceUnknown")
                      )}
                    </dd>
                  </div>
                </dl>
                {(item.app === "claude" || item.app === "codex") && (
                  <ChannelGenerationCheck
                    channelId={provider.id}
                    app={item.app}
                    evidence={item.generation}
                    disabled={busy || verificationBusy}
                    onRefresh={refresh}
                    onBusyChange={handleBusy}
                  />
                )}
                {item.app === "codex" && (
                  <ChannelGenerationCheck
                    channelId={provider.id}
                    app={item.app}
                    mode="stream"
                    evidence={item.streamGeneration}
                    disabled={busy || verificationBusy}
                    onRefresh={refresh}
                    onBusyChange={handleBusy}
                  />
                )}
                <div className="flex flex-wrap gap-2">
                  {item.current && (
                    <Button
                      variant="outline"
                      size="sm"
                      disabled={busy}
                      onClick={(event) => {
                        retryTrigger.current = event.currentTarget;
                        setTarget(item.app);
                      }}
                    >
                      {t("channelWorkbench.retryClient")}
                    </Button>
                  )}
                  {onClient && (
                    <Button
                      variant="outline"
                      size="sm"
                      disabled={busy}
                      onClick={() => onClient(item.app, item.providerId)}
                    >
                      {t("channelWorkbench.openClient")}
                    </Button>
                  )}
                  {onRouting && (
                    <Button
                      variant="ghost"
                      size="sm"
                      disabled={busy}
                      onClick={() => onRouting(item.app)}
                    >
                      {t("channelWorkbench.openRouting")}
                    </Button>
                  )}
                  <Button
                    variant="ghost"
                    size="sm"
                    disabled={busy}
                    onClick={() => onDiagnostics(item.app, status.proxyRunning)}
                  >
                    {t("channelWorkbench.diagnostics")}
                  </Button>
                </div>
              </section>
            ))}
          </div>
        </>
      )}
      <ConfirmDialog
        variant="info"
        isOpen={!!target}
        title={t("channelWorkbench.retryClient")}
        message={t("channelWorkbench.retryScope", {
          app: target ? t(`apps.${target}`) : "",
        })}
        confirmText={t("channelWorkbench.retryClient")}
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
    </section>
  );
}
