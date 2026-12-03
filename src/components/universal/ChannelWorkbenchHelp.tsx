import { CircleHelp } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogClose,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
} from "@/components/ui/dialog";

export function ChannelWorkbenchHelp() {
  const { t } = useTranslation();
  return (
    <Dialog>
      <DialogTrigger asChild>
        <Button
          variant="ghost"
          size="icon"
          aria-label={t("channelWorkbench.help")}
          title={t("channelWorkbench.help")}
        >
          <CircleHelp className="h-4 w-4" aria-hidden="true" />
        </Button>
      </DialogTrigger>
      <DialogContent zIndex="top" className="max-w-xl">
        <DialogHeader>
          <DialogTitle>{t("channelWorkbench.help")}</DialogTitle>
          <DialogDescription>{t("channelWorkbench.intro")}</DialogDescription>
        </DialogHeader>
        <div className="space-y-4 overflow-y-auto px-6 py-5 text-sm leading-relaxed">
          <p>{t("channelWorkbench.helpConnect")}</p>
          <p>{t("channelWorkbench.changeScope")}</p>
          <p>{t("channelWorkbench.helpStatus")}</p>
          <p>{t("channelSyncUndo.help")}</p>
          <p>{t("channelWorkbench.helpEvidence")}</p>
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
