import { useState, useCallback, useEffect, useRef } from "react";
import { useTranslation } from "react-i18next";
import { Layers, Link2, Plus } from "lucide-react";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import { ConfirmDialog } from "@/components/ConfirmDialog";
import { UniversalProviderCard } from "./UniversalProviderCard";
import { UniversalProviderFormModal } from "./UniversalProviderFormModal";
import { SharedChannelLinkModal } from "./SharedChannelLinkModal";
import { universalProvidersApi } from "@/lib/api";
import type {
  SharedChannelApp,
  SharedChannelSaveOutcome,
  UniversalProvider,
  UniversalProvidersMap,
} from "@/types";
import { deepClone } from "@/utils/deepClone";
import { ChannelWorkbenchStatus } from "./ChannelWorkbenchStatus";
import { ChannelWorkbenchHelp } from "./ChannelWorkbenchHelp";
import { FullScreenPanel } from "@/components/common/FullScreenPanel";
import { ManagementListSearch } from "@/components/common/ManagementListSearch";
import { RequestDiagnosticsPanel } from "@/components/proxy/RequestDiagnosticsPanel";

interface UniversalProviderPanelProps {
  initialEditId?: string;
  onEditConsumed?: () => void;
  initialApp?: SharedChannelApp;
  onFormOpenChange?: (open: boolean) => void;
  onClient?: (app: SharedChannelApp, id: string) => void;
  onRouting?: (app: SharedChannelApp) => void;
}

export function UniversalProviderPanel({
  initialEditId,
  onEditConsumed,
  initialApp,
  onFormOpenChange,
  onClient,
  onRouting,
}: UniversalProviderPanelProps) {
  const { t } = useTranslation();
  const [providers, setProviders] = useState<UniversalProvidersMap>({});
  const [loading, setLoading] = useState(true);
  const [isFormOpen, setIsFormOpen] = useState(false);
  const [isLinkOpen, setIsLinkOpen] = useState(false);
  const [editingProvider, setEditingProvider] =
    useState<UniversalProvider | null>(null);
  const [busyId, setBusyId] = useState<string | null>(null);
  const [verificationBusy, setVerificationBusy] = useState(false);
  const [selectedId, setSelectedId] = useState<string>();
  const [focusClient, setFocusClient] = useState<{
    app: SharedChannelApp;
    trigger: HTMLButtonElement;
  }>();
  const [search, setSearch] = useState("");
  const [syncFailures, setSyncFailures] = useState<
    Record<string, SharedChannelApp[]>
  >({});
  const [loadFailed, setLoadFailed] = useState(false);
  const addButton = useRef<HTMLButtonElement>(null);
  const selectedStatusButton = useRef<HTMLButtonElement>(null);
  const deleteTrigger = useRef<HTMLButtonElement | null>(null);
  const returnToStatus = useRef(false);
  const [diagnostic, setDiagnostic] = useState<{
    app: SharedChannelApp;
    running: boolean;
  }>();
  const [deleteConfirm, setDeleteConfirm] = useState<{
    open: boolean;
    id: string;
    name: string;
  }>({ open: false, id: "", name: "" });

  const loadProviders = useCallback(async () => {
    try {
      const data = await universalProvidersApi.getAll();
      setProviders(data);
      setLoadFailed(false);
    } catch {
      setLoadFailed(true);
      toast.error(t("universalProvider.loadError"));
    } finally {
      setLoading(false);
    }
  }, [t]);

  useEffect(() => {
    void loadProviders();
  }, [loadProviders]);

  useEffect(() => {
    onFormOpenChange?.(
      isFormOpen ||
        isLinkOpen ||
        deleteConfirm.open ||
        !!diagnostic ||
        verificationBusy,
    );
    return () => onFormOpenChange?.(false);
  }, [
    isFormOpen,
    isLinkOpen,
    deleteConfirm.open,
    diagnostic,
    verificationBusy,
    onFormOpenChange,
  ]);

  useEffect(() => {
    if (!initialEditId || loading) return;
    const provider = providers[initialEditId];
    if (provider) {
      setEditingProvider(provider);
      setIsFormOpen(true);
    } else {
      toast.error(t("universalProvider.channelMissing"));
    }
    onEditConsumed?.();
  }, [initialEditId, loading, providers, onEditConsumed, t]);

  const handleSave = useCallback(
    async (provider: UniversalProvider, token: string) => {
      const result = await universalProvidersApi.applyChange(provider, token);
      if (result.failedApps.length === 0)
        toast.success(t("channelWorkbench.savedNotice"));
      await loadProviders();
      return result;
    },
    [loadProviders, t],
  );

  const handleDelete = useCallback(async () => {
    if (!deleteConfirm.id || busyId) return;
    setBusyId(deleteConfirm.id);
    try {
      await universalProvidersApi.delete(deleteConfirm.id);
      setSyncFailures((previous) => {
        const next = { ...previous };
        delete next[deleteConfirm.id];
        return next;
      });
      setSelectedId((id) => (id === deleteConfirm.id ? undefined : id));
      toast.success(t("universalProvider.deleted"));
      await loadProviders();
    } catch {
      toast.error(t("universalProvider.deleteErrorHint"));
    } finally {
      setBusyId(null);
      setDeleteConfirm({ open: false, id: "", name: "" });
    }
  }, [deleteConfirm.id, busyId, loadProviders, t]);

  const handleDuplicate = useCallback(
    (provider: UniversalProvider) => {
      const copy = deepClone(provider);
      delete copy.childIds;
      setEditingProvider({
        ...copy,
        id: crypto.randomUUID(),
        name: t("universalProvider.copyName", { name: provider.name }),
        createdAt: Date.now(),
      });
      setIsFormOpen(true);
    },
    [t],
  );

  const providerList = Object.values(providers);
  const query = search.trim().toLowerCase();
  const matchingProviders = providerList.filter((provider) =>
    provider.name.toLowerCase().includes(query),
  );

  const showSavedChannel = (result?: SharedChannelSaveOutcome) => {
    returnToStatus.current = Boolean(result);
    if (!result) return;
    setFocusClient(undefined);
    setSelectedId(result.id);
    if (!result.name.toLowerCase().includes(query)) setSearch("");
    setSyncFailures((previous) => ({
      ...previous,
      [result.id]: result.failedApps,
    }));
  };

  const restoreEditorFocus = (trigger: HTMLElement | null) => {
    const target = returnToStatus.current
      ? selectedStatusButton.current
      : trigger;
    returnToStatus.current = false;
    return target?.isConnected && target !== document.body
      ? target
      : addButton.current;
  };

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-x-4 gap-y-2">
        <div className="flex min-w-0 items-center gap-2">
          <h2 className="text-lg font-semibold">
            {t("universalProvider.title")}
          </h2>
          <ChannelWorkbenchHelp />
        </div>
        <div className="flex flex-wrap gap-2">
          <Button
            data-testid="shared-channel-link-open"
            size="sm"
            variant="outline"
            className="h-auto min-h-8 max-w-full whitespace-normal"
            onClick={() => setIsLinkOpen(true)}
          >
            <Link2 className="h-4 w-4 shrink-0" aria-hidden="true" />
            {t("universalProvider.link.open")}
          </Button>
          <Button
            ref={addButton}
            data-testid="shared-channel-add"
            size="sm"
            className="h-auto min-h-8 max-w-full whitespace-normal bg-blue-600 hover:bg-blue-700"
            onClick={() => {
              setEditingProvider(null);
              setIsFormOpen(true);
            }}
          >
            <Plus className="h-4 w-4 shrink-0" aria-hidden="true" />
            {t("universalProvider.add")}
          </Button>
        </div>
      </div>
      {!loading && !loadFailed && providerList.length > 0 && (
        <fieldset disabled={verificationBusy} className="min-w-0">
          <ManagementListSearch
            value={search}
            onValueChange={(value) => {
              setFocusClient(undefined);
              setSearch(value);
            }}
            placeholder={t("channelWorkbench.search")}
            ariaLabel={t("channelWorkbench.search")}
            clearLabel={t("common.clear")}
            className="mb-0 max-w-sm"
          />
        </fieldset>
      )}
      {loading ? (
        <div
          className="flex items-center justify-center py-12"
          role="status"
          aria-label={t("common.loading")}
        >
          <div className="h-6 w-6 animate-spin rounded-full border-2 border-primary border-t-transparent" />
        </div>
      ) : loadFailed ? (
        <div role="alert" className="space-y-2 text-sm">
          <p>{t("universalProvider.loadError")}</p>
          <Button variant="outline" onClick={() => void loadProviders()}>
            {t("common.retry")}
          </Button>
        </div>
      ) : providerList.length === 0 ? (
        <div className="flex flex-col items-center justify-center rounded-xl border border-dashed py-12 text-center">
          <Layers className="mb-3 h-10 w-10 text-muted-foreground/50" />
          <p className="text-sm text-muted-foreground">
            {t("universalProvider.empty")}
          </p>
          <p className="mt-1 text-xs text-muted-foreground">
            {t("universalProvider.emptyHint")}
          </p>
        </div>
      ) : matchingProviders.length === 0 ? (
        <p role="status" className="px-1 py-4 text-sm text-muted-foreground">
          {t("channelWorkbench.noMatches")}
        </p>
      ) : (
        <div className="space-y-4">
          {matchingProviders.map((provider) => (
            <div
              key={provider.id}
              className="min-w-0 rounded-xl border border-border bg-card p-3 sm:p-4"
              data-channel-id={provider.id}
            >
              <UniversalProviderCard
                provider={provider}
                failedApps={syncFailures[provider.id]}
                busy={busyId !== null || verificationBusy}
                isStatusOpen={selectedId === provider.id}
                statusButtonRef={
                  selectedId === provider.id ? selectedStatusButton : undefined
                }
                onEdit={(selected) => {
                  setEditingProvider(selected);
                  setIsFormOpen(true);
                }}
                onDelete={(id, trigger) => {
                  deleteTrigger.current = trigger;
                  setDeleteConfirm({
                    open: true,
                    id,
                    name: providers[id].name,
                  });
                }}
                onToggleStatus={(id) => {
                  setFocusClient(undefined);
                  setSelectedId(selectedId === id ? undefined : id);
                }}
                onOpenClientStatus={(app, trigger) => {
                  setSelectedId(provider.id);
                  setFocusClient({ app, trigger });
                }}
                onDuplicate={handleDuplicate}
              />
              {selectedId === provider.id && (
                <ChannelWorkbenchStatus
                  provider={provider}
                  onBusyChange={setVerificationBusy}
                  onClient={onClient}
                  onRouting={onRouting}
                  focusClient={focusClient}
                  onFocusClientSettled={() => setFocusClient(undefined)}
                  failedApps={syncFailures[provider.id]}
                  onRetryResult={(app, failed) =>
                    setSyncFailures((previous) => ({
                      ...previous,
                      [provider.id]: [
                        ...(previous[provider.id] ?? []).filter(
                          (item) => item !== app,
                        ),
                        ...(failed ? [app] : []),
                      ],
                    }))
                  }
                  onDiagnostics={(app, running) =>
                    setDiagnostic({ app, running })
                  }
                />
              )}
            </div>
          ))}
        </div>
      )}
      {diagnostic && (
        <FullScreenPanel
          isOpen
          modal
          title={t("channelWorkbench.diagnostics")}
          onClose={() => setDiagnostic(undefined)}
        >
          <p className="text-sm text-muted-foreground">
            {t("channelWorkbench.diagnosticScope")}
          </p>
          <RequestDiagnosticsPanel
            running={diagnostic.running}
            initialApp={diagnostic.app}
          />
        </FullScreenPanel>
      )}
      <UniversalProviderFormModal
        isOpen={isFormOpen}
        onClose={(result) => {
          showSavedChannel(result);
          setIsFormOpen(false);
          setEditingProvider(null);
        }}
        restoreFocus={restoreEditorFocus}
        onSave={handleSave}
        editingProvider={editingProvider}
        initialApp={initialApp}
      />
      {isLinkOpen && (
        <SharedChannelLinkModal
          onClose={(result) => {
            showSavedChannel(result);
            setIsLinkOpen(false);
            if (!result) void loadProviders();
          }}
          onLinked={loadProviders}
          restoreFocus={restoreEditorFocus}
        />
      )}
      <ConfirmDialog
        isOpen={deleteConfirm.open}
        title={t("universalProvider.deleteConfirmTitle")}
        message={t(
          Object.values(providers[deleteConfirm.id]?.childIds ?? {}).some(
            Boolean,
          )
            ? "universalProvider.link.deleteDescription"
            : "universalProvider.deleteConfirmDescription",
          {
            name: deleteConfirm.name,
          },
        )}
        confirmText={t("common.delete")}
        pending={busyId === deleteConfirm.id}
        onCloseAutoFocus={() =>
          (deleteTrigger.current?.isConnected
            ? deleteTrigger.current
            : addButton.current
          )?.focus()
        }
        onConfirm={handleDelete}
        onCancel={() => setDeleteConfirm({ open: false, id: "", name: "" })}
      />
    </div>
  );
}
