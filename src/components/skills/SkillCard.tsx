import { useTranslation } from "react-i18next";
import {
  Card,
  CardContent,
  CardDescription,
  CardFooter,
  CardHeader,
  CardTitle,
} from "@/components/ui/card";
import { Button } from "@/components/ui/button";
import { Badge } from "@/components/ui/badge";
import { ExternalLink, Download, Settings2, Loader2 } from "lucide-react";
import { settingsApi } from "@/lib/api";
import type { DiscoverableSkill } from "@/lib/api/skills";

type SkillCardSkill = DiscoverableSkill & { installed: boolean };

interface SkillCardProps {
  skill: SkillCardSkill;
  onInstall: (key: string) => Promise<void>;
  onOpenInstalled?: () => void;
  targetAppLabel: string;
  disabled?: boolean;
  installing?: boolean;
  installs?: number;
}

export function SkillCard({
  skill,
  onInstall,
  onOpenInstalled,
  targetAppLabel,
  disabled = false,
  installing = false,
  installs,
}: SkillCardProps) {
  const { t } = useTranslation();

  const handleOpenGithub = async () => {
    if (skill.readmeUrl) {
      try {
        await settingsApi.openExternal(skill.readmeUrl);
      } catch (error) {
        console.error("Failed to open URL:", error);
      }
    }
  };

  const showDirectory =
    Boolean(skill.directory) &&
    skill.directory.trim().toLowerCase() !== skill.name.trim().toLowerCase();

  return (
    <Card
      className="flex h-full min-w-0 flex-col rounded-xl border bg-card shadow-none"
      data-skill-key={skill.key}
    >
      <CardHeader className="pb-3">
        <div className="flex items-start justify-between gap-2">
          <div className="flex-1 min-w-0">
            <CardTitle className="text-base font-semibold break-words [overflow-wrap:anywhere]">
              {skill.name}
            </CardTitle>
            <div className="mt-2 flex flex-wrap items-center gap-2">
              {showDirectory && (
                <CardDescription className="w-full break-all text-xs">
                  {skill.directory}
                </CardDescription>
              )}
              {skill.repoOwner && skill.repoName && (
                <span className="break-all text-xs text-muted-foreground">
                  {skill.repoOwner}/{skill.repoName}
                </span>
              )}
              {typeof installs === "number" && (
                <Badge
                  variant="secondary"
                  className="gap-1 text-xs font-normal"
                >
                  <Download className="h-3 w-3" aria-hidden="true" />
                  {installs.toLocaleString()}
                </Badge>
              )}
            </div>
          </div>
          {skill.installed && (
            <Badge
              variant="default"
              className="shrink-0 bg-green-600/90 hover:bg-green-600 dark:bg-green-700/90 dark:hover:bg-green-700 text-white border-0"
            >
              {t("skills.installed")}
            </Badge>
          )}
        </div>
      </CardHeader>
      {skill.description ? (
        <CardContent className="flex-1 pt-0">
          <p className="break-words text-sm text-muted-foreground line-clamp-4 leading-relaxed">
            {skill.description}
          </p>
        </CardContent>
      ) : (
        <CardContent className="flex-1 pt-0">
          <p className="text-sm leading-relaxed text-muted-foreground">
            {t("skills.discovery.noDescription")}
          </p>
        </CardContent>
      )}
      <CardFooter className="flex flex-wrap gap-2 pt-3 border-t border-border/50">
        {skill.readmeUrl && (
          <Button
            variant="ghost"
            size="sm"
            onClick={handleOpenGithub}
            disabled={disabled}
            className="flex-1"
            aria-label={t("skills.discovery.viewSkill", { name: skill.name })}
          >
            <ExternalLink className="h-3.5 w-3.5 mr-1.5" />
            {t("skills.view")}
          </Button>
        )}
        {skill.installed ? (
          <Button
            variant="outline"
            size="sm"
            onClick={onOpenInstalled}
            disabled={disabled || !onOpenInstalled}
            className="flex-1"
          >
            <Settings2 className="h-3.5 w-3.5 mr-1.5" />
            {t("skills.discovery.manageInstalled")}
          </Button>
        ) : (
          <Button
            variant="default"
            size="sm"
            onClick={() => void onInstall(skill.key)}
            disabled={disabled || !skill.repoOwner}
            className="flex-1"
          >
            {installing ? (
              <Loader2 className="h-3.5 w-3.5 mr-1.5 animate-spin" />
            ) : (
              <Download className="h-3.5 w-3.5 mr-1.5" />
            )}
            {installing
              ? t("skills.installing")
              : t("skills.discovery.installTo", { app: targetAppLabel })}
          </Button>
        )}
      </CardFooter>
    </Card>
  );
}
