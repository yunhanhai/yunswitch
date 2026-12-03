import { useTranslation } from "react-i18next";
import {
  AlertCircle,
  ChevronRight,
  Copy,
  Edit2,
  Globe,
  ListChecks,
  Trash2,
} from "lucide-react";
import type { Ref } from "react";
import { Button } from "@/components/ui/button";
import { ProviderIcon } from "@/components/ProviderIcon";
import type { SharedChannelApp, UniversalProvider } from "@/types";

const clients = [
  { app: "claude", label: "apps.claudeCode", icon: "claude" },
  { app: "codex", label: "apps.codex", icon: "openai" },
  { app: "gemini", label: "apps.gemini", icon: "gemini" },
] as const;

function sharedHost(value: string): string | undefined {
  try {
    const url = new URL(value);
    if (url.protocol === "http:" || url.protocol === "https:") return url.host;
  } catch {
    // Legacy entries with invalid addresses can still be opened for editing.
  }
}

interface UniversalProviderCardProps {
  provider: UniversalProvider;
  onEdit: (provider: UniversalProvider) => void;
  onDelete: (id: string, trigger: HTMLButtonElement) => void;
  onToggleStatus: (id: string) => void;
  onOpenClientStatus: (
    app: SharedChannelApp,
    trigger: HTMLButtonElement,
  ) => void;
  onDuplicate: (provider: UniversalProvider) => void;
  failedApps?: SharedChannelApp[];
  busy?: boolean;
  isStatusOpen?: boolean;
  statusButtonRef?: Ref<HTMLButtonElement>;
}

export function UniversalProviderCard({
  provider,
  onEdit,
  onDelete,
  onToggleStatus,
  onOpenClientStatus,
  onDuplicate,
  failedApps,
  busy = false,
  isStatusOpen = false,
  statusButtonRef,
}: UniversalProviderCardProps) {
  const { t } = useTranslation();
  const enabledClients = clients.filter(({ app }) => provider.apps[app]);
  const host = sharedHost(provider.baseUrl);

  return (
    <div className="space-y-3">
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div className="flex min-w-0 flex-[1_1_18rem] items-start gap-3">
          <div
            aria-hidden="true"
            className="flex h-10 w-10 shrink-0 items-center justify-center rounded-lg bg-accent"
          >
            <ProviderIcon icon={provider.icon} name={provider.name} size={24} />
          </div>
          <div className="min-w-0">
            <h3 className="text-base font-semibold [overflow-wrap:anywhere]">
              {provider.name}
            </h3>
            {host && (
              <p className="mt-1 flex items-start gap-1.5 text-xs text-muted-foreground">
                <Globe className="h-4 w-4 shrink-0" aria-hidden="true" />
                <span className="min-w-0 [overflow-wrap:anywhere]">
                  <span className="sr-only">
                    {t("channelWorkbench.sharedHost")}{" "}
                  </span>
                  {host}
                </span>
              </p>
            )}
          </div>
        </div>
        <div className="flex max-w-full flex-wrap items-center gap-1">
          <Button
            type="button"
            variant="outline"
            size="sm"
            className="h-auto min-h-8 max-w-full whitespace-normal text-left"
            data-testid="shared-channel-edit"
            onClick={() => onEdit(provider)}
            disabled={busy}
          >
            <Edit2 className="h-4 w-4 shrink-0" aria-hidden="true" />
            {t("common.edit")}
          </Button>
          <Button
            type="button"
            variant="ghost"
            size="icon"
            className="h-8 w-8"
            onClick={() => onDuplicate(provider)}
            disabled={busy}
            aria-label={t("universalProvider.duplicate")}
            title={t("universalProvider.duplicate")}
          >
            <Copy className="h-4 w-4" aria-hidden="true" />
          </Button>
          <Button
            type="button"
            variant="ghost"
            size="icon"
            className="h-8 w-8 text-red-700 dark:text-red-300"
            onClick={(event) => onDelete(provider.id, event.currentTarget)}
            disabled={busy}
            aria-label={t("common.delete")}
            title={t("common.delete")}
          >
            <Trash2 className="h-4 w-4" aria-hidden="true" />
          </Button>
        </div>
      </div>
      {provider.notes && (
        <p className="line-clamp-2 text-xs text-muted-foreground [overflow-wrap:anywhere]">
          {provider.notes}
        </p>
      )}
      <div className="space-y-2 border-t border-border pt-3">
        {enabledClients.length > 0 ? (
          <ul className="grid grid-cols-[repeat(auto-fit,minmax(min(100%,10.5rem),1fr))] gap-2">
            {enabledClients.map(({ app, label, icon }) => {
              const name = t(label);
              const failed = failedApps?.includes(app);
              return (
                <li key={app} className="min-w-0">
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    data-channel-open-client={app}
                    className="h-auto min-h-10 w-full justify-start rounded-lg border-border bg-muted/50 px-3 py-2 text-left text-sm whitespace-normal text-foreground"
                    onClick={(event) => {
                      event.currentTarget.focus({ preventScroll: true });
                      onOpenClientStatus(app, event.currentTarget);
                    }}
                    disabled={busy}
                  >
                    <span className="shrink-0" aria-hidden="true">
                      <ProviderIcon icon={icon} name={name} size={17} />
                    </span>
                    <span className="min-w-0 flex-1 [overflow-wrap:anywhere]">
                      {name}
                      {failed && (
                        <span className="mt-0.5 flex items-center gap-1 text-xs text-amber-800 dark:text-amber-200">
                          <AlertCircle
                            className="h-3.5 w-3.5 shrink-0"
                            aria-hidden="true"
                          />
                          {t("channelWorkbench.syncFailedLabel")}
                        </span>
                      )}
                    </span>
                    <span className="sr-only">
                      {t("channelWorkbench.openStatus")}
                    </span>
                    <ChevronRight
                      className="h-4 w-4 shrink-0 text-muted-foreground"
                      aria-hidden="true"
                    />
                  </Button>
                </li>
              );
            })}
          </ul>
        ) : (
          <p className="text-xs text-muted-foreground">
            {t("universalProvider.noAppsEnabled")}
          </p>
        )}
        <Button
          type="button"
          ref={statusButtonRef}
          variant="ghost"
          size="sm"
          data-testid="channel-workbench-toggle-status"
          onClick={() => onToggleStatus(provider.id)}
          disabled={busy}
          aria-expanded={isStatusOpen}
          className="h-auto min-h-8 max-w-full whitespace-normal text-left"
        >
          <ListChecks className="h-4 w-4 shrink-0" aria-hidden="true" />
          {t("channelWorkbench.status")}
        </Button>
      </div>
    </div>
  );
}
