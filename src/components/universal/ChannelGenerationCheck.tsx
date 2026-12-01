import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { Loader2 } from "lucide-react";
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
import type { GenerationPlan, VerificationEvidence } from "@/types";

export function ChannelGenerationCheck({
  channelId,
  app,
  evidence,
  disabled,
  onRefresh,
  onBusyChange,
}: {
  channelId: string;
  app: string;
  evidence?: VerificationEvidence;
  disabled?: boolean;
  onRefresh: () => Promise<void>;
  onBusyChange?: (busy: boolean) => void;
}) {
  const { t, i18n } = useTranslation();
  const [open, setOpen] = useState(false);
  const [plan, setPlan] = useState<GenerationPlan>();
  const [stage, setStage] = useState<
    "idle" | "previewing" | "confirm" | "running" | "cancelling"
  >("idle");
  const [error, setError] = useState<string>();
  const [expired, setExpired] = useState(false);
  const generation = useRef(0);
  const running = useRef(false);
  const planRef = useRef<GenerationPlan>();
  const busy = stage !== "idle";
  useEffect(() => {
    onBusyChange?.(busy);
    return () => onBusyChange?.(false);
  }, [busy, onBusyChange]);
  useEffect(
    () => () => {
      generation.current += 1;
      if (planRef.current)
        void universalProvidersApi
          .cancelGeneration(planRef.current.id)
          .catch(() => undefined);
    },
    [],
  );
  useEffect(() => {
    if (!plan || stage !== "confirm") return;
    const timer = window.setTimeout(
      () => setExpired(true),
      Math.max(0, plan.expiresAt - Date.now()),
    );
    return () => window.clearTimeout(timer);
  }, [plan, stage]);
  const prepare = async () => {
    if (running.current || stage === "previewing") return;
    const request = ++generation.current;
    setOpen(true);
    setError(undefined);
    setPlan(undefined);
    setExpired(false);
    setStage("previewing");
    try {
      const next = await universalProvidersApi.previewGeneration(
        channelId,
        app,
      );
      if (request !== generation.current) {
        void universalProvidersApi
          .cancelGeneration(next.id)
          .catch(() => undefined);
        return;
      }
      planRef.current = next;
      setPlan(next);
      setStage("confirm");
    } catch {
      if (request === generation.current) {
        setError("previewError");
        setStage("idle");
      }
    }
  };
  const close = () => {
    if (running.current) return;
    generation.current += 1;
    if (planRef.current)
      void universalProvidersApi
        .cancelGeneration(planRef.current.id)
        .catch(() => undefined);
    planRef.current = undefined;
    setPlan(undefined);
    setStage("idle");
    setOpen(false);
  };
  const run = async () => {
    if (!plan || running.current || expired || Date.now() >= plan.expiresAt)
      return;
    running.current = true;
    setStage("running");
    setError(undefined);
    try {
      await universalProvidersApi.runGeneration(plan.id);
      await onRefresh();
      planRef.current = undefined;
      setPlan(undefined);
      setOpen(false);
    } catch {
      setPlan(undefined);
      planRef.current = undefined;
      setError("runError");
      await onRefresh();
    } finally {
      running.current = false;
      setStage("idle");
    }
  };
  const cancel = async () => {
    if (!plan || stage === "cancelling") return;
    setStage("cancelling");
    try {
      await universalProvidersApi.cancelGeneration(plan.id);
    } catch {
      setError("cancelError");
      setStage("running");
    }
  };
  const result = evidence?.result;
  const unavailable = evidence && !evidence.available;
  return (
    <div className="space-y-2 border-t pt-3" data-generation-app={app}>
      <p className="text-sm font-medium">
        {t("channelGeneration.evidenceTitle")}
      </p>
      {result ? (
        <div
          className="space-y-1 text-sm"
          data-generation-state={evidence?.state}
        >
          <p>
            {t(`channelGeneration.states.${evidence?.state}`)} ·{" "}
            {t(`channelGeneration.outcomes.${result.outcome}`, {
              defaultValue: t("channelGeneration.outcomes.unconfirmed"),
            })}
          </p>
          <p className="break-words text-xs text-muted-foreground">
            {result.model} ·{" "}
            {result.protocol === "anthropic"
              ? "Anthropic Messages"
              : "OpenAI Responses"}
          </p>
          <p className="text-xs text-muted-foreground">
            {new Date(result.startedAt).toLocaleString(i18n.language)} →{" "}
            {new Date(result.finishedAt).toLocaleTimeString(i18n.language)}
            {result.httpStatus ? ` · HTTP ${result.httpStatus}` : ""}
          </p>
        </div>
      ) : (
        <p className="text-sm text-muted-foreground">
          {t(
            evidence?.state === "running"
              ? "channelGeneration.running"
              : "channelGeneration.unknown",
          )}
        </p>
      )}
      {result && (
        <p className="text-xs text-muted-foreground">
          {t("channelGeneration.scope")}
        </p>
      )}
      {unavailable && (
        <p className="text-xs text-muted-foreground">
          {t("channelGeneration.unsupported")}
        </p>
      )}
      <Button
        size="sm"
        variant="outline"
        disabled={
          disabled || busy || unavailable || evidence?.state === "running"
        }
        data-testid={`generation-prepare-${app}`}
        onClick={() => void prepare()}
      >
        {t("channelGeneration.prepare")}
      </Button>
      <Dialog
        open={open}
        onOpenChange={(next) => {
          if (!next) close();
        }}
      >
        <DialogContent
          zIndex="top"
          className="max-w-xl"
          onEscapeKeyDown={(event) => {
            if (running.current) event.preventDefault();
          }}
        >
          <DialogHeader>
            <DialogTitle>
              {t("channelGeneration.title", { app: t(`apps.${app}`) })}
            </DialogTitle>
            <DialogDescription>
              {t("channelGeneration.scope")}
            </DialogDescription>
          </DialogHeader>
          <div
            className="min-h-0 space-y-4 overflow-y-auto px-6 py-4"
            data-testid="generation-confirmation"
          >
            {stage === "previewing" && (
              <p role="status" className="text-sm">
                {t("common.loading")}
              </p>
            )}
            {error && (
              <p
                role="alert"
                className="text-sm text-red-700 dark:text-red-300"
              >
                {t(`channelGeneration.${error}`)}
              </p>
            )}
            {plan && (
              <>
                <dl className="space-y-2 text-sm">
                  {[
                    ["target", plan.origin],
                    ["model", plan.model],
                    [
                      "protocol",
                      plan.protocol === "anthropic"
                        ? "Anthropic Messages"
                        : "OpenAI Responses",
                    ],
                  ].map(([label, value]) => (
                    <div
                      key={label}
                      className="grid grid-cols-[5rem_1fr] gap-3"
                    >
                      <dt className="text-muted-foreground">
                        {t(`channelGeneration.${label}`)}
                      </dt>
                      <dd className="break-all">{value}</dd>
                    </div>
                  ))}
                </dl>
                <div>
                  <p className="mb-2 text-sm font-medium">
                    {t("channelGeneration.content")}
                  </p>
                  <pre className="whitespace-pre-wrap break-words rounded-lg bg-muted p-3 text-sm">
                    {plan.prompt}
                  </pre>
                </div>
                <p className="text-sm">
                  {t("channelGeneration.limits", {
                    tokens: plan.maxOutputTokens,
                    seconds: plan.timeoutSeconds,
                  })}
                </p>
                <p className="text-sm">{t("channelGeneration.cost")}</p>
                <p className="text-sm text-muted-foreground">
                  {t("channelGeneration.route")}
                </p>
                <p className="text-sm text-muted-foreground">
                  {t("channelGeneration.privacy")}
                </p>
                {expired && (
                  <p
                    role="alert"
                    className="text-sm text-red-700 dark:text-red-300"
                  >
                    {t("channelGeneration.expired")}
                  </p>
                )}
              </>
            )}
            {running.current && (
              <p role="status" className="flex items-center gap-2 text-sm">
                <Loader2 className="h-4 w-4 animate-spin" aria-hidden="true" />
                {t(
                  stage === "cancelling"
                    ? "channelGeneration.cancelling"
                    : "channelGeneration.running",
                )}
              </p>
            )}
          </div>
          <DialogFooter>
            {running.current ? (
              <Button
                variant="outline"
                onClick={() => void cancel()}
                disabled={stage === "cancelling"}
              >
                {t("channelGeneration.cancel")}
              </Button>
            ) : (
              <>
                <Button variant="outline" onClick={close}>
                  {t("common.cancel")}
                </Button>
                {plan && (
                  <Button
                    data-testid="generation-send"
                    disabled={expired || stage !== "confirm"}
                    onClick={() => void run()}
                  >
                    {t("channelGeneration.send")}
                  </Button>
                )}
              </>
            )}
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  );
}
