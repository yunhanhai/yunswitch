import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { universalProvidersApi } from "@/lib/api";
import type { ChannelSyncUndoPreview, SharedChannelLinkApp } from "@/types";

const fieldLabels: Record<string, string> = {
  ANTHROPIC_MODEL: "universalProvider.model",
  ANTHROPIC_DEFAULT_HAIKU_MODEL: "channelSyncUndo.haiku",
  ANTHROPIC_DEFAULT_SONNET_MODEL: "channelSyncUndo.sonnet",
  ANTHROPIC_DEFAULT_OPUS_MODEL: "channelSyncUndo.opus",
  model: "universalProvider.model",
  model_reasoning_effort: "universalProvider.reasoningEffort",
};

type Failure = "unavailable" | "conflict" | "expired" | "writeFailed";
type View =
  | { state: "loading" }
  | { state: "preview"; preview: ChannelSyncUndoPreview }
  | { state: "error"; kind: Failure };

function safeFailure(error: unknown, fallback: Failure): Failure {
  return error === "unavailable" ||
    error === "conflict" ||
    error === "expired" ||
    error === "writeFailed"
    ? error
    : fallback;
}

export function ChannelSyncUndoDialog({
  id,
  app,
  appLabel,
  onClose,
  onRefresh,
  onRestored,
  onReturnFocus,
}: {
  id: string;
  app: SharedChannelLinkApp;
  appLabel: string;
  onClose: () => void;
  onRefresh: () => Promise<void>;
  onRestored: () => void;
  onReturnFocus: () => void;
}) {
  const { t, i18n } = useTranslation();
  const [view, setView] = useState<View>({ state: "loading" });
  const [saving, setSaving] = useState(false);
  const savingRef = useRef(false);
  const [attempt, setAttempt] = useState(0);
  const title = useRef<HTMLHeadingElement>(null);
  const feedback = useRef<HTMLParagraphElement>(null);

  useEffect(() => {
    let active = true;
    void universalProvidersApi.previewSyncUndo(id, app).then(
      (preview) => {
        if (!active) return;
        setView(
          preview.expiresAt > Date.now()
            ? { state: "preview", preview }
            : { state: "error", kind: "expired" },
        );
      },
      (error: unknown) => {
        if (active)
          setView({ state: "error", kind: safeFailure(error, "unavailable") });
      },
    );
    return () => {
      active = false;
    };
  }, [id, app, attempt]);

  useEffect(() => {
    if (view.state !== "preview" || saving) return;
    const timer = window.setTimeout(
      () => setView({ state: "error", kind: "expired" }),
      Math.max(0, view.preview.expiresAt - Date.now()),
    );
    return () => window.clearTimeout(timer);
  }, [view, saving]);

  useEffect(() => {
    if (view.state === "error") feedback.current?.focus();
  }, [view.state]);

  const confirm = async () => {
    if (view.state !== "preview" || savingRef.current) return;
    if (view.preview.expiresAt <= Date.now()) {
      setView({ state: "error", kind: "expired" });
      return;
    }
    savingRef.current = true;
    setSaving(true);
    try {
      await universalProvidersApi.undoSync(id, app, view.preview.token);
      await onRefresh();
      onRestored();
    } catch (error) {
      setView({ state: "error", kind: safeFailure(error, "writeFailed") });
      await onRefresh();
    } finally {
      savingRef.current = false;
      setSaving(false);
    }
  };

  const retryPreview =
    view.state === "error" &&
    (view.kind === "expired" || view.kind === "writeFailed");

  return (
    <Dialog
      open
      onOpenChange={(open) => !open && !savingRef.current && onClose()}
    >
      <DialogContent
        zIndex="top"
        className="max-w-xl"
        data-testid="channel-sync-undo-dialog"
        onEscapeKeyDown={(event) => {
          if (savingRef.current) event.preventDefault();
        }}
        onOpenAutoFocus={(event) => {
          event.preventDefault();
          title.current?.focus();
        }}
        onCloseAutoFocus={(event) => {
          event.preventDefault();
          onReturnFocus();
        }}
      >
        <DialogHeader className="px-4 py-4 text-left sm:px-6">
          <DialogTitle ref={title} tabIndex={-1}>
            {t("channelSyncUndo.title", { app: appLabel })}
          </DialogTitle>
          <DialogDescription>
            {t("channelSyncUndo.scope", { app: appLabel })}
          </DialogDescription>
        </DialogHeader>
        <div
          role="region"
          aria-label={t("channelWorkbench.preview")}
          tabIndex={view.state === "preview" ? 0 : undefined}
          className="min-h-0 space-y-3 overflow-y-auto px-4 py-4 focus-visible:outline focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-ring sm:px-6"
        >
          {view.state === "loading" && (
            <p role="status" className="text-sm text-muted-foreground">
              {t("channelWorkbench.previewing")}
            </p>
          )}
          {view.state === "error" && (
            <p
              ref={feedback}
              tabIndex={-1}
              role="alert"
              className="rounded-md border border-red-500/30 bg-red-500/5 p-3 text-sm text-red-800 dark:text-red-200"
            >
              {t(`channelSyncUndo.errors.${view.kind}`)}
            </p>
          )}
          {view.state === "preview" && (
            <>
              <p className="text-xs text-muted-foreground">
                {t("channelSyncUndo.syncedAt", {
                  time: new Date(view.preview.syncedAt).toLocaleString(
                    i18n.language,
                  ),
                })}
              </p>
              <ul className="divide-y overflow-hidden rounded-lg border">
                {view.preview.changes.map(({ field, current, restore }) => (
                  <li key={field} className="space-y-2 p-3">
                    <p className="text-sm font-medium">
                      {fieldLabels[field] ? t(fieldLabels[field]) : field}
                    </p>
                    <dl className="grid gap-2 text-sm sm:grid-cols-2">
                      <div className="space-y-1">
                        <dt className="text-xs text-muted-foreground">
                          {t("channelSyncUndo.currentValue")}
                        </dt>
                        <dd className="rounded-md bg-muted px-2 py-1.5 font-mono text-xs [overflow-wrap:anywhere]">
                          {current ?? t("channelSyncUndo.unset")}
                        </dd>
                      </div>
                      <div className="space-y-1">
                        <dt className="text-xs text-muted-foreground">
                          {t("channelSyncUndo.restoredValue")}
                        </dt>
                        <dd className="rounded-md bg-accent px-2 py-1.5 font-mono text-xs [overflow-wrap:anywhere]">
                          {restore ?? t("channelSyncUndo.unset")}
                        </dd>
                      </div>
                    </dl>
                  </li>
                ))}
              </ul>
            </>
          )}
        </div>
        <DialogFooter className="flex flex-wrap flex-col gap-2 px-4 py-3 sm:flex-row sm:px-6">
          <Button variant="outline" disabled={saving} onClick={onClose}>
            {t(view.state === "error" ? "common.close" : "common.cancel")}
          </Button>
          {retryPreview && (
            <Button
              onClick={() => {
                setView({ state: "loading" });
                setAttempt((value) => value + 1);
                title.current?.focus();
              }}
            >
              {t("channelSyncUndo.previewAgain")}
            </Button>
          )}
          {view.state === "preview" && (
            <Button
              data-testid="channel-sync-undo-confirm"
              className="bg-blue-700 hover:bg-blue-800 dark:bg-blue-600 dark:hover:bg-blue-700 aria-disabled:opacity-60"
              aria-disabled={saving || undefined}
              onClick={() => void confirm()}
            >
              {t(
                saving
                  ? "channelSyncUndo.restoring"
                  : "channelSyncUndo.confirm",
              )}
            </Button>
          )}
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
