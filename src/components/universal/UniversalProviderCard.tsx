import { useTranslation } from "react-i18next";
import { Edit2, Trash2, RefreshCw, Globe, Copy } from "lucide-react";
import type { Ref } from "react";
import { Button } from "@/components/ui/button";
import { ProviderIcon } from "@/components/ProviderIcon";
import type { UniversalProvider } from "@/types";

interface UniversalProviderCardProps {
  provider: UniversalProvider;
  onEdit: (provider: UniversalProvider) => void;
  onDelete: (id: string, trigger: HTMLButtonElement) => void;
  onSync: (id: string) => void;
  onDuplicate: (provider: UniversalProvider) => void;
  busy?: boolean;
  isStatusOpen?: boolean;
  statusButtonRef?: Ref<HTMLButtonElement>;
}

export function UniversalProviderCard({
  provider,
  onEdit,
  onDelete,
  onSync,
  onDuplicate,
  busy = false,
  isStatusOpen = false,
  statusButtonRef,
}: UniversalProviderCardProps) {
  const { t } = useTranslation();

  // 获取启用的应用列表
  const enabledApps: string[] = [
    provider.apps.claude ? "Claude" : null,
    provider.apps.codex ? "Codex" : null,
    provider.apps.gemini ? "Gemini" : null,
  ].filter((app): app is string => app !== null);

  return (
    <div className="space-y-3 pb-4">
      {/* 头部：图标和名称 */}
      <div className="flex flex-col items-start justify-between gap-3 sm:flex-row">
        <div className="flex min-w-0 w-full flex-1 items-start gap-3">
          <div className="flex h-10 w-10 shrink-0 items-center justify-center rounded-lg bg-accent">
            <ProviderIcon icon={provider.icon} name={provider.name} size={24} />
          </div>
          <div className="min-w-0">
            <h3 className="break-words font-semibold text-foreground">
              {provider.name}
            </h3>
            <p className="break-words text-xs text-muted-foreground">
              {provider.providerType}
            </p>
          </div>
        </div>

        {/* 操作按钮 */}
        <div className="flex max-w-full shrink-0 flex-wrap items-center gap-1">
          <Button
            ref={statusButtonRef}
            variant="ghost"
            size="sm"
            onClick={() => onSync(provider.id)}
            disabled={busy}
            aria-expanded={isStatusOpen}
            className="h-auto min-h-8 max-w-full whitespace-normal"
          >
            <RefreshCw className="h-4 w-4 shrink-0" aria-hidden="true" />
            {t("channelWorkbench.status")}
          </Button>
          <Button
            variant="ghost"
            size="icon"
            className="h-8 w-8"
            onClick={() => onDuplicate(provider)}
            disabled={busy}
            aria-label={t("universalProvider.duplicate")}
            title={t("universalProvider.duplicate", { defaultValue: "复制" })}
          >
            <Copy className="h-4 w-4" />
          </Button>
          <Button
            variant="ghost"
            size="icon"
            className="h-8 w-8"
            data-testid="shared-channel-edit"
            onClick={() => onEdit(provider)}
            disabled={busy}
            aria-label={t("common.edit")}
            title={t("common.edit", { defaultValue: "编辑" })}
          >
            <Edit2 className="h-4 w-4" />
          </Button>
          <Button
            variant="ghost"
            size="icon"
            className="h-8 w-8 text-destructive hover:text-destructive"
            onClick={(event) => onDelete(provider.id, event.currentTarget)}
            disabled={busy}
            aria-label={t("common.delete")}
            title={t("common.delete", { defaultValue: "删除" })}
          >
            <Trash2 className="h-4 w-4" />
          </Button>
        </div>
      </div>

      {/* 配置信息 */}
      <div className="mt-4 space-y-2">
        {/* Base URL */}
        <div className="flex items-center gap-2 text-sm">
          <Globe className="h-3.5 w-3.5 shrink-0 text-muted-foreground" />
          <span className="min-w-0 truncate text-muted-foreground">
            {provider.baseUrl || "-"}
          </span>
        </div>

        {/* 启用的应用 */}
        <div className="flex flex-wrap gap-1.5">
          {enabledApps.map((app) => (
            <span
              key={app}
              className="inline-flex items-center rounded-full bg-primary/10 px-2 py-0.5 text-xs font-medium text-primary"
            >
              {app}
            </span>
          ))}
          {enabledApps.length === 0 && (
            <span className="text-xs text-muted-foreground">
              {t("universalProvider.noAppsEnabled", {
                defaultValue: "未启用任何应用",
              })}
            </span>
          )}
        </div>
      </div>

      {/* 备注 */}
      {provider.notes && (
        <p className="mt-3 text-xs text-muted-foreground line-clamp-2">
          {provider.notes}
        </p>
      )}
    </div>
  );
}
