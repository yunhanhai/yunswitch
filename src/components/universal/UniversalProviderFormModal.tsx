import { useState, useEffect, useCallback, useId, useRef } from "react";
import { useTranslation } from "react-i18next";
import { Eye, EyeOff, Loader2, RefreshCw } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Switch } from "@/components/ui/switch";
import { FullScreenPanel } from "@/components/common/FullScreenPanel";
import { ProviderIcon } from "@/components/ProviderIcon";
import { universalProvidersApi } from "@/lib/api";
import type {
  ChannelChangePreview,
  SharedChannelApp,
  SharedChannelSaveOutcome,
  SharedChannelSaveResult,
  UniversalProvider,
  UniversalProviderConnections,
  UniversalProviderModels,
} from "@/types";
import {
  universalProviderPresets,
  createUniversalProviderFromPreset,
  type UniversalProviderPreset,
} from "@/config/universalProviderPresets";
import { deepClone } from "@/utils/deepClone";

interface UniversalProviderFormModalProps {
  isOpen: boolean;
  onClose: (result?: SharedChannelSaveOutcome) => void;
  restoreFocus?: (trigger: HTMLElement | null) => HTMLElement | null;
  onSave: (
    provider: UniversalProvider,
    token: string,
  ) => Promise<SharedChannelSaveResult>;
  editingProvider?: UniversalProvider | null;
  initialPreset?: UniversalProviderPreset | null;
  initialApp?: SharedChannelApp;
}

const appDetails = {
  claude: { name: "Claude Code", icon: "claude", native: "anthropic" },
  codex: { name: "Codex", icon: "openai", native: "openai_responses" },
  gemini: { name: "Gemini CLI", icon: "gemini", native: "gemini_native" },
} as const;
const apps = Object.keys(appDetails) as SharedChannelApp[];
const protocolNames = {
  anthropic: "Anthropic Messages",
  openai_responses: "OpenAI Responses",
  openai_chat: "OpenAI Chat Completions",
  gemini_native: "Gemini Native",
} as const;

function isValidApiUrl(value: string) {
  try {
    const url = new URL(value);
    return (
      (url.protocol === "http:" || url.protocol === "https:") &&
      !!url.hostname &&
      !url.username &&
      !url.password &&
      !url.href.includes("#")
    );
  } catch {
    return false;
  }
}

export function UniversalProviderFormModal({
  isOpen,
  onClose,
  onSave,
  editingProvider,
  initialPreset,
  initialApp,
  restoreFocus,
}: UniversalProviderFormModalProps) {
  const { t } = useTranslation();
  const formId = useId();
  const [draft, setDraft] = useState<UniversalProvider | null>(null);
  const [showApiKey, setShowApiKey] = useState(false);
  const [isSaving, setIsSaving] = useState(false);
  const submitting = useRef(false);
  const [errorKey, setErrorKey] = useState<string | null>(null);
  const [invalidUrlId, setInvalidUrlId] = useState<string>();
  const [failedApps, setFailedApps] = useState<SharedChannelApp[]>([]);
  const [preview, setPreview] = useState<ChannelChangePreview>();
  const [isPreviewing, setIsPreviewing] = useState(false);
  const previewGeneration = useRef(0);
  const activePreview = useRef<number>();
  const formRef = useRef<HTMLFormElement>(null);
  const initializedSession = useRef<string | null>(null);
  const previewHeading = useRef<HTMLHeadingElement>(null);
  const feedback = useRef<HTMLParagraphElement>(null);
  const nameInput = useRef<HTMLInputElement>(null);
  const returningToDraft = useRef(false);
  const needsSync = failedApps.length > 0;

  useEffect(() => {
    if (!preview || isSaving) return;
    const timer = window.setTimeout(
      () => {
        setPreview(undefined);
        setErrorKey("channelWorkbench.previewExpired");
      },
      Math.max(0, preview.expiresAt - Date.now()),
    );
    return () => window.clearTimeout(timer);
  }, [preview, isSaving]);

  // Refreshes of the saved list must not overwrite an open draft.
  useEffect(() => {
    if (!isOpen) {
      initializedSession.current = null;
      previewGeneration.current += 1;
      activePreview.current = undefined;
      returningToDraft.current = false;
      setPreview(undefined);
      setDraft(null);
      setIsPreviewing(false);
      return;
    }
    const session = editingProvider?.id ?? "new";
    if (initializedSession.current === session) return;
    initializedSession.current = session;
    const next = editingProvider
      ? deepClone(editingProvider)
      : createUniversalProviderFromPreset(
          initialPreset || universalProviderPresets[0],
          crypto.randomUUID(),
          "",
          "",
        );
    if (!editingProvider) {
      next.apps = {
        claude: initialApp ? initialApp === "claude" : true,
        codex: initialApp ? initialApp === "codex" : true,
        gemini: initialApp === "gemini",
      };
    }
    setDraft(next);
    setShowApiKey(false);
    setErrorKey(null);
    setInvalidUrlId(undefined);
    setFailedApps([]);
    setPreview(undefined);
  }, [isOpen, editingProvider, initialPreset, initialApp]);

  useEffect(() => {
    if (!isOpen || isSaving) return;
    if (preview) {
      previewHeading.current?.focus();
    } else if (errorKey || needsSync) {
      feedback.current?.focus();
    } else if (returningToDraft.current) {
      returningToDraft.current = false;
      nameInput.current?.focus();
    }
  }, [isOpen, isSaving, preview, errorKey, needsSync]);

  const focusInvalidUrl = useCallback((id: string) => {
    const field = formRef.current?.querySelector<HTMLInputElement>(`#${id}`);
    field?.focus({ preventScroll: true });
    // Leave enough room below the input for the inline error above the footer.
    field?.scrollIntoView?.({ block: "center" });
  }, []);

  useEffect(() => {
    if (invalidUrlId) focusInvalidUrl(invalidUrlId);
  }, [focusInvalidUrl, invalidUrlId]);

  const updateDraft = useCallback((patch: Partial<UniversalProvider>) => {
    previewGeneration.current += 1;
    setPreview(undefined);
    setErrorKey(null);
    setDraft((previous) => (previous ? { ...previous, ...patch } : previous));
  }, []);

  const updateConnection = (
    app: SharedChannelApp,
    field: string,
    value: string,
  ) => {
    if (!draft) return;
    if (field === "baseUrl" && invalidUrlId === `shared-${app}-baseUrl`) {
      setInvalidUrlId(undefined);
    }
    updateDraft({
      connections: {
        ...draft.connections,
        [app]: { ...draft.connections?.[app], [field]: value || undefined },
      } as UniversalProviderConnections,
    });
  };

  const updateModel = (app: SharedChannelApp, field: string, value: string) => {
    if (!draft) return;
    updateDraft({
      models: {
        ...draft.models,
        [app]: { ...draft.models[app], [field]: value },
      },
    });
  };

  const valid =
    !!draft?.name.trim() &&
    !!draft?.baseUrl.trim() &&
    !!draft?.apiKey.trim() &&
    apps.some((app) => draft.apps[app]);

  const buildProvider = () => {
    if (!draft) return null;
    return {
      ...draft,
      name: draft.name.trim(),
      baseUrl: draft.baseUrl.trim(),
      apiKey: draft.apiKey.trim(),
      websiteUrl: draft.websiteUrl?.trim() || undefined,
      notes: draft.notes?.trim() || undefined,
    };
  };

  const handleSave = async () => {
    const provider = buildProvider();
    if (!provider || !valid || submitting.current || (!preview && !needsSync))
      return;
    if (preview && preview.expiresAt <= Date.now()) {
      setPreview(undefined);
      setErrorKey("channelWorkbench.previewExpired");
      return;
    }
    submitting.current = true;
    setIsSaving(true);
    setErrorKey(null);
    try {
      let result: SharedChannelSaveResult;
      if (needsSync) {
        const remaining: SharedChannelApp[] = [];
        for (const app of failedApps) {
          try {
            const retry = await universalProvidersApi.retryClient(
              provider.id,
              app,
            );
            remaining.push(...retry.failedApps);
          } catch {
            remaining.push(app);
          }
        }
        result = { saved: true, syncedApps: [], failedApps: remaining };
      } else {
        result = await onSave(provider, preview!.token);
      }
      // A committed partial result is no longer a pending preview. Its expiry
      // must not later tell the user that the saved changes were not applied.
      setPreview(undefined);
      setFailedApps(result.failedApps);
      if (result.failedApps.length === 0) {
        onClose({ id: provider.id, name: provider.name, failedApps: [] });
      } else if (needsSync) {
        setErrorKey("channelWorkbench.retrySyncFailed");
      }
    } catch {
      // IPC errors can include configuration values. Show only local, safe guidance.
      setPreview(undefined);
      setErrorKey("channelWorkbench.applyError");
    } finally {
      submitting.current = false;
      setIsSaving(false);
    }
  };

  const handlePreview = async () => {
    const provider = buildProvider();
    if (!provider || !valid || activePreview.current !== undefined) return;
    const invalidClient = apps.find((app) => {
      const url = provider.connections?.[app]?.baseUrl?.trim();
      return provider.apps[app] && url && !isValidApiUrl(url);
    });
    const invalidId = !isValidApiUrl(provider.baseUrl)
      ? "baseUrl"
      : invalidClient
        ? `shared-${invalidClient}-baseUrl`
        : undefined;
    if (invalidId) {
      setErrorKey(null);
      if (invalidUrlId === invalidId) {
        focusInvalidUrl(invalidId);
      } else {
        setInvalidUrlId(invalidId);
      }
      return;
    }
    setInvalidUrlId(undefined);
    const generation = ++previewGeneration.current;
    activePreview.current = generation;
    setIsPreviewing(true);
    setErrorKey(null);
    try {
      const result = await universalProvidersApi.previewChange(provider);
      if (generation === previewGeneration.current) {
        if (result.expiresAt <= Date.now()) {
          setErrorKey("channelWorkbench.previewExpired");
        } else {
          setPreview(result);
        }
      }
    } catch {
      if (generation === previewGeneration.current) {
        setErrorKey("universalProvider.previewError");
      }
    } finally {
      if (generation === activePreview.current) {
        activePreview.current = undefined;
        setIsPreviewing(false);
      }
    }
  };

  const requestClose = () => {
    if (!submitting.current) {
      previewGeneration.current += 1;
      onClose(
        draft && needsSync
          ? { id: draft.id, name: draft.name.trim(), failedApps }
          : undefined,
      );
    }
  };

  const modelInput = (
    app: SharedChannelApp,
    field: string,
    label: string,
    placeholder: string,
  ) => {
    const model = draft?.models[app] as Record<string, string> | undefined;
    const id = `shared-${app}-${field}`;
    return (
      <div className="space-y-1" key={field}>
        <Label htmlFor={id} className="text-xs">
          {label}
        </Label>
        <Input
          id={id}
          data-testid={`shared-channel-${app}-${field}`}
          value={model?.[field] || ""}
          onChange={(event) => updateModel(app, field, event.target.value)}
          placeholder={placeholder}
        />
      </div>
    );
  };

  const isBusy = isSaving || isPreviewing;
  const isEditing = !preview && !needsSync;
  const submitLabel = t(
    isSaving
      ? needsSync
        ? "channelWorkbench.syncing"
        : "universalProvider.saving"
      : isPreviewing
        ? "channelWorkbench.previewing"
        : needsSync
          ? "channelWorkbench.retryFailed"
          : preview
            ? "channelWorkbench.confirm"
            : "channelWorkbench.preview",
  );
  const urlError = (id: string) =>
    invalidUrlId === id && (
      <p
        id={`${id}-error`}
        role="alert"
        className="text-xs text-red-700 dark:text-red-300"
      >
        {t("channelWorkbench.invalidApiUrl")}
      </p>
    );

  return (
    <FullScreenPanel
      isOpen={isOpen && !!draft}
      modal
      closeDisabled={isSaving}
      restoreFocus={restoreFocus}
      title={t(
        editingProvider ? "universalProvider.edit" : "universalProvider.add",
      )}
      onClose={requestClose}
      footer={
        <>
          <Button
            variant="outline"
            onClick={requestClose}
            disabled={isSaving}
            className="h-auto min-h-9 max-w-full whitespace-normal"
          >
            {t(needsSync ? "channelWorkbench.repair" : "common.cancel")}
          </Button>
          {preview && (
            <Button
              variant="outline"
              disabled={isSaving}
              className="h-auto min-h-9 max-w-full whitespace-normal"
              onClick={() => {
                returningToDraft.current = true;
                setPreview(undefined);
              }}
            >
              {t("channelWorkbench.editDraft")}
            </Button>
          )}
          <Button
            data-testid="shared-channel-submit"
            type={isEditing ? "submit" : "button"}
            form={isEditing ? formId : undefined}
            onClick={isEditing ? undefined : handleSave}
            disabled={!valid}
            aria-disabled={isBusy || undefined}
            className="h-auto min-h-9 max-w-full whitespace-normal bg-blue-600 hover:bg-blue-700 aria-disabled:cursor-wait aria-disabled:opacity-60"
          >
            {isBusy ? (
              <Loader2
                className="h-4 w-4 shrink-0 motion-safe:animate-spin"
                aria-hidden="true"
              />
            ) : (
              <RefreshCw className="h-4 w-4 shrink-0" aria-hidden="true" />
            )}
            {submitLabel}
          </Button>
          <span aria-live="polite" className="sr-only">
            {isBusy ? submitLabel : ""}
          </span>
        </>
      }
    >
      {draft && preview && (
        <section
          className="mx-auto max-w-4xl space-y-5"
          data-testid="channel-change-preview"
          aria-label={t("channelWorkbench.preview")}
        >
          <h3
            ref={previewHeading}
            tabIndex={-1}
            className="rounded text-lg font-semibold focus-visible:outline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ring"
          >
            {t("channelWorkbench.preview")}
          </h3>
          <p className="text-sm font-medium">
            {preview.apps.map((item) => appDetails[item.app].name).join(" · ")}
          </p>
          <p className="text-sm text-muted-foreground">
            {t("channelWorkbench.previewScope")}
          </p>
          <p className="text-xs text-muted-foreground">
            {t("channelWorkbench.previewExpiry", {
              time: new Date(preview.expiresAt).toLocaleTimeString(),
            })}
          </p>
          {preview.apps.map((item) => (
            <section key={item.app} className="space-y-3 border-t pt-4">
              <h4 className="font-semibold">
                {appDetails[item.app].name} ·{" "}
                {t(`channelWorkbench.actions.${item.action}`)}
              </h4>
              <p className="text-sm">
                {t(
                  item.action === "unlink"
                    ? "channelWorkbench.unlinkImpact"
                    : item.action === "remove"
                      ? "channelWorkbench.removeImpact"
                      : item.current
                        ? "channelWorkbench.currentImpact"
                        : "channelWorkbench.storedImpact",
                )}
              </p>
              {item.connectionChanged && (
                <p className="text-sm">
                  {t("channelWorkbench.connectionChanged")}
                </p>
              )}
              <p className="text-sm">
                {t(
                  item.credentialChanged
                    ? "channelWorkbench.keyChanged"
                    : "channelWorkbench.keyUnchanged",
                )}
              </p>
              <div className="grid gap-3 sm:grid-cols-2">
                {(["before", "after"] as const).map((side) => (
                  <div key={side} className="min-w-0">
                    <p className="mb-2 text-sm font-medium">
                      {t(`channelWorkbench.${side}`)}
                    </p>
                    <pre className="whitespace-pre-wrap break-all rounded-lg bg-muted p-3 text-xs">
                      {item[side]
                        ? JSON.stringify(item[side], null, 2)
                        : t("channelWorkbench.noConfiguration")}
                    </pre>
                  </div>
                ))}
              </div>
            </section>
          ))}
        </section>
      )}
      {draft && needsSync && (
        <section className="mx-auto max-w-2xl space-y-3 rounded-xl border border-amber-500/40 bg-amber-500/5 p-4">
          <h3 className="font-semibold">
            {t("channelWorkbench.syncIncomplete")}
          </h3>
          <p
            ref={feedback}
            tabIndex={-1}
            role={errorKey ? "alert" : "status"}
            className="rounded text-sm leading-relaxed focus-visible:outline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ring"
          >
            {t(errorKey ?? "universalProvider.partialSync", {
              apps: failedApps.map((app) => appDetails[app].name).join(", "),
            })}
          </p>
        </section>
      )}
      {draft && isEditing && (
        <form
          id={formId}
          ref={formRef}
          noValidate
          onSubmit={(event) => {
            event.preventDefault();
            void handlePreview();
          }}
          className="space-y-6"
        >
          {errorKey && (
            <p
              ref={feedback}
              tabIndex={-1}
              role="alert"
              className="rounded-lg border border-destructive/40 p-3 text-sm text-red-700 focus-visible:outline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ring dark:text-red-300"
            >
              {t(errorKey)}
            </p>
          )}
          {!editingProvider && (
            <div className="space-y-3">
              <Label>{t("universalProvider.selectPreset")}</Label>
              <div className="flex flex-wrap gap-2">
                {universalProviderPresets.map((preset) => (
                  <Button
                    key={preset.providerType}
                    type="button"
                    variant={
                      draft.providerType === preset.providerType
                        ? "default"
                        : "outline"
                    }
                    aria-pressed={draft.providerType === preset.providerType}
                    onClick={() =>
                      updateDraft({
                        providerType: preset.providerType,
                        name: preset.isCustomTemplate ? "" : preset.name,
                        models: deepClone(
                          preset.defaultModels,
                        ) as UniversalProviderModels,
                        websiteUrl: preset.websiteUrl,
                        icon: preset.icon,
                        iconColor: preset.iconColor,
                      })
                    }
                  >
                    <ProviderIcon
                      icon={preset.icon}
                      name={preset.name}
                      size={16}
                    />
                    {preset.isCustomTemplate
                      ? t("universalProvider.customGateway")
                      : preset.name}
                  </Button>
                ))}
              </div>
            </div>
          )}
          <div className="space-y-4">
            <div className="space-y-2">
              <Label htmlFor="name">{t("universalProvider.name")}</Label>
              <Input
                ref={nameInput}
                id="name"
                data-testid="shared-channel-name"
                required
                value={draft.name}
                onChange={(event) => updateDraft({ name: event.target.value })}
                placeholder={t("universalProvider.namePlaceholder")}
              />
            </div>
            <div className="space-y-2">
              <Label htmlFor="baseUrl">{t("universalProvider.baseUrl")}</Label>
              <Input
                id="baseUrl"
                data-testid="shared-channel-base-url"
                type="url"
                required
                aria-invalid={invalidUrlId === "baseUrl" || undefined}
                aria-describedby={
                  invalidUrlId === "baseUrl"
                    ? "baseUrl-error shared-base-url-hint"
                    : "shared-base-url-hint"
                }
                value={draft.baseUrl}
                onChange={(event) => {
                  if (invalidUrlId === "baseUrl") setInvalidUrlId(undefined);
                  updateDraft({ baseUrl: event.target.value });
                }}
                placeholder="https://api.example.com"
              />
              {urlError("baseUrl")}
              <p
                id="shared-base-url-hint"
                className="text-xs text-muted-foreground"
              >
                {t("universalProvider.baseUrlHint")}
              </p>
            </div>
            <div className="space-y-2">
              <Label htmlFor="apiKey">{t("universalProvider.apiKey")}</Label>
              <div className="relative">
                <Input
                  id="apiKey"
                  data-testid="shared-channel-api-key"
                  type={showApiKey ? "text" : "password"}
                  required
                  value={draft.apiKey}
                  onChange={(event) =>
                    updateDraft({ apiKey: event.target.value })
                  }
                  autoComplete="off"
                  spellCheck={false}
                  placeholder="sk-..."
                  className="pr-10"
                />
                <Button
                  type="button"
                  variant="ghost"
                  size="icon"
                  className="absolute right-0 top-0 h-full px-3"
                  onClick={() => setShowApiKey(!showApiKey)}
                  aria-label={t(
                    showApiKey
                      ? "universalProvider.hideKey"
                      : "universalProvider.showKey",
                  )}
                >
                  {showApiKey ? (
                    <EyeOff className="h-4 w-4" />
                  ) : (
                    <Eye className="h-4 w-4" />
                  )}
                </Button>
              </div>
            </div>
          </div>
          <fieldset
            className="min-w-0 space-y-3"
            aria-describedby="shared-clients-hint"
          >
            <legend className="text-sm font-medium">
              {t("universalProvider.enabledApps")}
            </legend>
            <p
              id="shared-clients-hint"
              className="text-xs text-muted-foreground"
            >
              {t("universalProvider.appsHint")}
            </p>
            {apps.map((app) => {
              const detail = appDetails[app];
              const urlId = `shared-${app}-baseUrl`;
              const protocol =
                app === "gemini"
                  ? "gemini_native"
                  : draft.connections?.[app]?.apiFormat ||
                    draft.meta?.apiFormat ||
                    detail.native;
              const needsRouting = protocol !== detail.native;
              return (
                <div key={app} className="space-y-4 rounded-lg border p-4">
                  <div className="flex items-center justify-between gap-3">
                    <Label
                      htmlFor={`shared-${app}-enabled`}
                      className="flex items-center gap-2 font-medium"
                    >
                      <ProviderIcon
                        icon={detail.icon}
                        name={detail.name}
                        size={20}
                      />
                      {detail.name}
                    </Label>
                    <Switch
                      id={`shared-${app}-enabled`}
                      data-testid={`shared-channel-app-${app}`}
                      checked={draft.apps[app]}
                      onCheckedChange={(checked) => {
                        if (!checked && invalidUrlId === urlId) {
                          setInvalidUrlId(undefined);
                        }
                        updateDraft({
                          apps: { ...draft.apps, [app]: checked },
                        });
                      }}
                    />
                  </div>
                  {draft.childIds?.[app] && (
                    <p className="text-sm text-muted-foreground">
                      {t("universalProvider.link.disableHint")}
                    </p>
                  )}
                  {draft.apps[app] && (
                    <div className="space-y-3">
                      <div className="space-y-1">
                        <Label htmlFor={urlId} className="text-xs">
                          {t("universalProvider.appBaseUrl")}
                        </Label>
                        <Input
                          id={urlId}
                          type="url"
                          aria-invalid={invalidUrlId === urlId || undefined}
                          aria-describedby={
                            invalidUrlId === urlId
                              ? `${urlId}-error`
                              : undefined
                          }
                          value={draft.connections?.[app]?.baseUrl || ""}
                          onChange={(event) =>
                            updateConnection(app, "baseUrl", event.target.value)
                          }
                          placeholder={
                            draft.baseUrl || "https://api.example.com"
                          }
                        />
                        {urlError(urlId)}
                      </div>
                      {app !== "gemini" && (
                        <div className="space-y-1">
                          <Label
                            htmlFor={`shared-${app}-apiFormat`}
                            className="text-xs"
                          >
                            {t("universalProvider.protocol")}
                          </Label>
                          <select
                            id={`shared-${app}-apiFormat`}
                            value={protocol}
                            onChange={(event) =>
                              updateConnection(
                                app,
                                "apiFormat",
                                event.target.value,
                              )
                            }
                            className="flex h-9 w-full rounded-md border border-input bg-background px-3 py-1 text-sm focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                          >
                            {Object.entries(protocolNames)
                              .filter(
                                ([value]) =>
                                  app === "claude" || value !== "gemini_native",
                              )
                              .map(([value, label]) => (
                                <option key={value} value={value}>
                                  {label}
                                </option>
                              ))}
                          </select>
                        </div>
                      )}
                      {needsRouting && (
                        <p className="text-xs text-amber-600 dark:text-amber-400">
                          {t("universalProvider.routingRequired")}
                        </p>
                      )}
                      <div className="grid gap-3 sm:grid-cols-2">
                        {modelInput(
                          app,
                          "model",
                          t("universalProvider.model"),
                          "",
                        )}
                        {app === "claude" && (
                          <>
                            {modelInput(app, "haikuModel", "Haiku", "")}
                            {modelInput(app, "sonnetModel", "Sonnet", "")}
                            {modelInput(app, "opusModel", "Opus", "")}
                          </>
                        )}
                        {app === "codex" &&
                          modelInput(
                            app,
                            "reasoningEffort",
                            t("universalProvider.reasoningEffort"),
                            "high",
                          )}
                      </div>
                    </div>
                  )}
                </div>
              );
            })}
            {!apps.some((app) => draft.apps[app]) && (
              <p role="alert" className="text-sm text-destructive">
                {t("universalProvider.selectApp")}
              </p>
            )}
            <p className="text-xs text-muted-foreground">
              {t("universalProvider.modelHint")}
            </p>
          </fieldset>
          <details className="rounded-lg border p-4">
            <summary className="cursor-pointer text-sm font-medium">
              {t("universalProvider.optionalDetails")}
            </summary>
            <div className="mt-4 space-y-3">
              <Label htmlFor="websiteUrl">
                {t("universalProvider.websiteUrl")}
              </Label>
              <Input
                id="websiteUrl"
                type="url"
                value={draft.websiteUrl || ""}
                onChange={(event) =>
                  updateDraft({ websiteUrl: event.target.value })
                }
                placeholder="https://example.com"
              />
              <Label htmlFor="notes">{t("universalProvider.notes")}</Label>
              <Input
                id="notes"
                value={draft.notes || ""}
                onChange={(event) => updateDraft({ notes: event.target.value })}
              />
            </div>
          </details>
        </form>
      )}
    </FullScreenPanel>
  );
}
