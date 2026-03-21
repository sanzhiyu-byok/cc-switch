import { useMemo } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { Cable, Copy, RefreshCw } from "lucide-react";
import { Button } from "@/components/ui/button";
import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from "@/components/ui/popover";
import { useForwarderStatus, useRefreshForwarderRoutes } from "@/lib/query";
import { extractErrorMessage } from "@/utils/errorUtils";
import { cn } from "@/lib/utils";

async function writeClipboard(text: string): Promise<void> {
  if (navigator?.clipboard?.writeText) {
    await navigator.clipboard.writeText(text);
    return;
  }

  const textarea = document.createElement("textarea");
  textarea.value = text;
  textarea.style.position = "fixed";
  textarea.style.opacity = "0";
  document.body.appendChild(textarea);
  textarea.focus();
  textarea.select();
  document.execCommand("copy");
  document.body.removeChild(textarea);
}

export default function ForwarderStatusPopover() {
  const { t } = useTranslation();
  const { data, isLoading, isFetching, refetch } = useForwarderStatus();
  const refreshRoutes = useRefreshForwarderRoutes();

  const status = useMemo(
    () =>
      data ?? {
        running: false,
        routeCount: 0,
        routes: [],
      },
    [data],
  );

  const copyAllChains = async () => {
    const text = status.routes.map((route) => route.chain).join("\n");
    if (!text) return;
    try {
      await writeClipboard(text);
      toast.success(
        t("forwarder.copiedAll", { defaultValue: "已复制全部转发链路" }),
        { closeButton: true },
      );
    } catch (error) {
      toast.error(
        t("forwarder.copyFailed", {
          defaultValue: "复制失败: {{error}}",
          error: extractErrorMessage(error),
        }),
      );
    }
  };

  const copyChain = async (chain: string) => {
    try {
      await writeClipboard(chain);
      toast.success(
        t("forwarder.copiedChain", { defaultValue: "已复制转发链路" }),
        { closeButton: true },
      );
    } catch (error) {
      toast.error(
        t("forwarder.copyFailed", {
          defaultValue: "复制失败: {{error}}",
          error: extractErrorMessage(error),
        }),
      );
    }
  };

  const refreshStatus = async () => {
    try {
      await refetch();
      toast.success(
        t("forwarder.refreshed", { defaultValue: "转发器状态已刷新" }),
        { closeButton: true },
      );
    } catch (error) {
      toast.error(
        t("forwarder.refreshFailed", {
          defaultValue: "刷新失败: {{error}}",
          error: extractErrorMessage(error),
        }),
      );
    }
  };

  const rebuildRoutes = async () => {
    try {
      await refreshRoutes.mutateAsync();
      toast.success(
        t("forwarder.recovered", { defaultValue: "转发链路已重建" }),
        { closeButton: true },
      );
    } catch (error) {
      toast.error(
        t("forwarder.recoverFailed", {
          defaultValue: "重建失败: {{error}}",
          error: extractErrorMessage(error),
        }),
      );
    }
  };

  return (
    <Popover>
      <PopoverTrigger asChild>
        <Button
          variant="ghost"
          size="sm"
          className={cn(
            "gap-1.5 px-2.5",
            status.running
              ? "text-emerald-600 hover:text-emerald-700 dark:text-emerald-400 dark:hover:text-emerald-300"
              : "text-muted-foreground",
          )}
          title={t("forwarder.title", { defaultValue: "本地转发器" })}
        >
          <Cable className="h-4 w-4" />
          <span className="text-xs">
            {status.running
              ? t("forwarder.running", { defaultValue: "转发中" })
              : t("forwarder.stopped", { defaultValue: "转发器" })}
          </span>
          {status.routeCount > 0 && (
            <span className="rounded bg-emerald-500/15 px-1.5 py-0.5 text-[10px] leading-none">
              {status.routeCount}
            </span>
          )}
        </Button>
      </PopoverTrigger>
      <PopoverContent className="w-[380px] p-3" align="end">
        <div className="flex items-center justify-between">
          <div className="space-y-0.5">
            <div className="text-sm font-medium">
              {status.running
                ? t("forwarder.panelRunning", { defaultValue: "转发器运行中" })
                : t("forwarder.panelStopped", { defaultValue: "暂无转发链路" })}
            </div>
            <div className="text-xs text-muted-foreground">
              {t("forwarder.routeCount", {
                defaultValue: "{{count}} 条链路",
                count: status.routeCount,
              })}
            </div>
          </div>
          <div className="flex items-center gap-1">
            <Button
              variant="ghost"
              size="icon"
              onClick={() => void refreshStatus()}
              title={t("forwarder.refreshStatus", { defaultValue: "刷新状态" })}
              className="h-7 w-7"
            >
              <RefreshCw
                className={cn(
                  "h-3.5 w-3.5",
                  (isFetching || isLoading) && "animate-spin",
                )}
              />
            </Button>
            <Button
              variant="ghost"
              size="icon"
              onClick={() => void rebuildRoutes()}
              title={t("forwarder.refreshRoutes", { defaultValue: "重建链路" })}
              className="h-7 w-7"
              disabled={refreshRoutes.isPending}
            >
              <Cable
                className={cn(
                  "h-3.5 w-3.5",
                  refreshRoutes.isPending && "animate-pulse",
                )}
              />
            </Button>
            <Button
              variant="ghost"
              size="icon"
              onClick={() => void copyAllChains()}
              title={t("forwarder.copyAll", { defaultValue: "复制全部链路" })}
              className="h-7 w-7"
              disabled={status.routeCount === 0}
            >
              <Copy className="h-3.5 w-3.5" />
            </Button>
          </div>
        </div>

        <div className="mt-3 max-h-64 overflow-auto space-y-2 pr-1">
          {status.routes.length === 0 ? (
            <div className="rounded-md border border-dashed p-3 text-xs text-muted-foreground">
              {t("forwarder.empty", {
                defaultValue: "当前没有生效的本地转发链路。",
              })}
            </div>
          ) : (
            status.routes.map((route) => (
              <div
                key={`${route.appType}:${route.providerId}`}
                className="rounded-md border p-2"
              >
                <div className="flex items-start justify-between gap-2">
                  <div className="text-xs leading-5 break-all">
                    {route.chain}
                  </div>
                  <Button
                    variant="ghost"
                    size="icon"
                    className="h-6 w-6 shrink-0"
                    onClick={() => void copyChain(route.chain)}
                    title={t("forwarder.copyCurrent", {
                      defaultValue: "复制此链路",
                    })}
                  >
                    <Copy className="h-3 w-3" />
                  </Button>
                </div>
                <div className="mt-1 text-[11px] text-muted-foreground">
                  {route.appType} / {route.providerId} /{" "}
                  {route.connectionOverride}
                </div>
              </div>
            ))
          )}
        </div>
      </PopoverContent>
    </Popover>
  );
}
