import { useState } from "react";
import {
  CircleHelp,
  Search,
  Download,
  ToggleRight,
  RefreshCw,
  BookOpen,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogClose,
  DialogFooter,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
} from "@/components/ui/dialog";

export function SkillsHelpButton({ disabled = false }: { disabled?: boolean }) {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);
  const sections = [
    ["find", Search],
    ["install", Download],
    ["enable", ToggleRight],
    ["replace", RefreshCw],
    ["use", BookOpen],
  ] as const;
  return (
    <Dialog open={open} onOpenChange={setOpen}>
      <DialogTrigger asChild>
        <Button
          type="button"
          variant="ghost"
          size="icon"
          disabled={disabled}
          className="h-8 w-8 shrink-0 text-muted-foreground"
          aria-label={t("skills.guide.open")}
          title={t("skills.guide.open")}
          data-testid="skills-help"
        >
          <CircleHelp className="h-4 w-4" aria-hidden="true" />
        </Button>
      </DialogTrigger>
      <DialogContent
        zIndex="top"
        className="max-w-xl"
        overlayClassName="backdrop-blur-none"
      >
        <DialogHeader>
          <DialogTitle>{t("skills.guide.title")}</DialogTitle>
          <DialogDescription>{t("skills.guide.intro")}</DialogDescription>
        </DialogHeader>
        <div
          tabIndex={0}
          role="region"
          aria-label={t("skills.guide.title")}
          className="min-h-0 space-y-5 overflow-y-auto px-6 py-4 [scrollbar-width:thin] [&::-webkit-scrollbar]:block [&::-webkit-scrollbar]:w-2 [&::-webkit-scrollbar-thumb]:rounded-full [&::-webkit-scrollbar-thumb]:bg-border focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring"
        >
          {sections.map(([key, Icon]) => (
            <section key={key} className="flex items-start gap-3">
              <Icon
                className="mt-0.5 h-4 w-4 shrink-0 text-primary"
                aria-hidden="true"
              />
              <div className="space-y-1">
                <h3 className="text-sm font-semibold">
                  {t(`skills.guide.${key}Title`)}
                </h3>
                <p className="text-sm leading-relaxed text-muted-foreground">
                  {t(`skills.guide.${key}Body`)}
                </p>
              </div>
            </section>
          ))}
        </div>
        <DialogFooter>
          <DialogClose asChild>
            <Button variant="outline">{t("common.close")}</Button>
          </DialogClose>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
