import React from "react";
import { createPortal } from "react-dom";
import { motion, AnimatePresence, useReducedMotion } from "framer-motion";
import { ArrowLeft } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogTitle } from "@/components/ui/dialog";
import {
  isWindows,
  isLinux,
  DRAG_REGION_ATTR,
  DRAG_REGION_STYLE,
} from "@/lib/platform";
import { isTextEditableTarget } from "@/utils/domUtils";
import { cn } from "@/lib/utils";

interface FullScreenPanelProps {
  isOpen: boolean;
  title: string;
  onClose: () => void;
  children: React.ReactNode;
  footer?: React.ReactNode;
  modal?: boolean;
  closeDisabled?: boolean;
  restoreFocus?: (trigger: HTMLElement | null) => HTMLElement | null;
  /** Entry/exit motion. Nested navigation panels can opt into a horizontal transition. */
  motionPreset?: "fade" | "slide-from-right";
  /**
   * 覆盖内容区滚动容器的内边距/间距类。默认 `px-6 py-6 space-y-6`。
   * 通过 `cn`(twMerge) 合并，传入如 `pt-3` 只覆盖顶部内边距，其余保持默认。
   */
  contentClassName?: string;
}

const DRAG_BAR_HEIGHT = isWindows() || isLinux() ? 0 : 28; // px - match App.tsx
const HEADER_HEIGHT = 64; // px - match App.tsx

let bodyScrollLockCount = 0;
let bodyOverflowBeforeFirstLock: string | null = null;

const lockBodyScroll = () => {
  if (bodyScrollLockCount === 0) {
    bodyOverflowBeforeFirstLock = document.body.style.overflow;
    document.body.style.overflow = "hidden";
  }
  bodyScrollLockCount += 1;
};

const unlockBodyScroll = () => {
  bodyScrollLockCount = Math.max(0, bodyScrollLockCount - 1);
  if (bodyScrollLockCount === 0) {
    document.body.style.overflow = bodyOverflowBeforeFirstLock ?? "";
    bodyOverflowBeforeFirstLock = null;
  }
};

/**
 * Reusable full-screen panel component
 * Handles portal rendering, header with back button, and footer
 * Uses solid theme colors without transparency
 */
export const FullScreenPanel: React.FC<FullScreenPanelProps> = ({
  isOpen,
  title,
  onClose,
  children,
  footer,
  modal = false,
  closeDisabled = false,
  restoreFocus,
  contentClassName,
  motionPreset = "fade",
}) => {
  const { t } = useTranslation();
  const prefersReducedMotion = useReducedMotion();
  const shouldSlideFromRight =
    motionPreset === "slide-from-right" && !prefersReducedMotion;
  const previousFocus = React.useRef<HTMLElement | null>(null);
  const titleRef = React.useRef<HTMLHeadingElement>(null);

  React.useEffect(() => {
    if (!isOpen || modal) return;

    lockBodyScroll();
    return unlockBodyScroll;
  }, [isOpen, modal]);

  // ESC 键关闭面板
  const onCloseRef = React.useRef(onClose);

  React.useEffect(() => {
    onCloseRef.current = onClose;
  }, [onClose]);

  React.useEffect(() => {
    if (!isOpen || modal) return;

    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        // 子组件（例如 Radix 的 Select/Dialog/Dropdown）如果已经消费了 ESC，就不要再关闭整个面板
        if (event.defaultPrevented) {
          return;
        }

        if (isTextEditableTarget(event.target)) {
          return; // 让输入框自己处理 ESC（比如清空、失焦等）
        }

        event.stopPropagation(); // 阻止事件继续冒泡到 window，避免触发 App.tsx 的全局监听
        onCloseRef.current();
      }
    };

    // 使用冒泡阶段监听，让子组件（如 Radix UI）优先处理 ESC
    window.addEventListener("keydown", handleKeyDown, false);
    return () => {
      window.removeEventListener("keydown", handleKeyDown, false);
    };
  }, [isOpen, modal]);

  const titleClassName =
    "select-none text-lg font-semibold text-foreground [overflow-wrap:anywhere]";
  const panel = (
    <>
      {DRAG_BAR_HEIGHT > 0 && (
        <div
          className="shrink-0"
          data-tauri-drag-region
          style={
            {
              WebkitAppRegion: "drag",
              height: DRAG_BAR_HEIGHT,
            } as React.CSSProperties
          }
        />
      )}
      <div
        className="flex shrink-0 items-center"
        {...DRAG_REGION_ATTR}
        style={
          {
            ...DRAG_REGION_STYLE,
            backgroundColor: "hsl(var(--background))",
            minHeight: HEADER_HEIGHT,
          } as React.CSSProperties
        }
      >
        <div
          className={cn(
            "flex w-full items-center gap-4 px-6",
            modal && "gap-3 px-4 sm:gap-4 sm:px-6",
          )}
          {...DRAG_REGION_ATTR}
          style={{ ...DRAG_REGION_STYLE } as React.CSSProperties}
        >
          <Button
            type="button"
            variant="outline"
            size="icon"
            disabled={closeDisabled}
            onClick={onClose}
            aria-label={t("common.back")}
            className="shrink-0 select-none rounded-lg"
            style={{ WebkitAppRegion: "no-drag" } as React.CSSProperties}
          >
            <ArrowLeft className="h-4 w-4" aria-hidden="true" />
          </Button>
          {modal ? (
            <DialogTitle
              ref={titleRef}
              tabIndex={-1}
              className={cn(
                titleClassName,
                "rounded focus-visible:outline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ring",
              )}
            >
              {title}
            </DialogTitle>
          ) : (
            <h2 className={titleClassName}>{title}</h2>
          )}
        </div>
      </div>
      <div
        className={cn(
          "min-h-0 flex-1 overflow-y-auto",
          !modal && "scroll-overlay",
        )}
      >
        <div
          className={cn(
            "w-full space-y-6 px-6 py-6",
            modal && "px-4 py-4 sm:px-6 sm:py-6",
            contentClassName,
          )}
        >
          {children}
        </div>
      </div>
      {footer && (
        <div className="shrink-0 border-t border-border-default bg-background py-4">
          <div
            className={cn(
              "flex items-center justify-end gap-3 px-6",
              modal && "flex-wrap gap-2 px-4 sm:gap-3 sm:px-6",
            )}
          >
            {footer}
          </div>
        </div>
      )}
    </>
  );

  if (modal) {
    return (
      <Dialog
        open={isOpen}
        onOpenChange={(open) => {
          if (!open && !closeDisabled) onClose();
        }}
      >
        <DialogContent
          variant="fullscreen"
          zIndex="alert"
          className="h-full w-full motion-safe:animate-fade-in"
          aria-modal="true"
          aria-describedby={undefined}
          onOpenAutoFocus={(event) => {
            event.preventDefault();
            previousFocus.current =
              document.activeElement instanceof HTMLElement
                ? document.activeElement
                : null;
            titleRef.current?.focus();
          }}
          onCloseAutoFocus={(event) => {
            event.preventDefault();
            const trigger = previousFocus.current;
            const target = restoreFocus ? restoreFocus(trigger) : trigger;
            if (target?.isConnected) target.focus();
          }}
          onEscapeKeyDown={(event) => {
            if (
              closeDisabled ||
              event.isComposing ||
              isTextEditableTarget(event.target)
            ) {
              event.preventDefault();
            }
          }}
        >
          {panel}
        </DialogContent>
      </Dialog>
    );
  }

  return createPortal(
    <AnimatePresence>
      {isOpen && (
        <motion.div
          initial={
            prefersReducedMotion
              ? false
              : shouldSlideFromRight
                ? { x: "100%" }
                : { opacity: 0 }
          }
          animate={shouldSlideFromRight ? { x: 0 } : { opacity: 1 }}
          exit={shouldSlideFromRight ? { x: "100%" } : { opacity: 0 }}
          transition={
            shouldSlideFromRight
              ? { duration: 0.26, ease: [0.22, 1, 0.36, 1] }
              : { duration: prefersReducedMotion ? 0 : 0.2 }
          }
          className="fixed inset-0 z-[60] flex flex-col"
          style={{ backgroundColor: "hsl(var(--background))" }}
        >
          {panel}
        </motion.div>
      )}
    </AnimatePresence>,
    document.body,
  );
};
