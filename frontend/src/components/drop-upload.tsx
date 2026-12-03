/**
 * 拖拽上传的 UI 层：
 * - DropUpload：文件页的常驻入口条（拖到任意位置即可上传 + 点击选择文件/文件夹 + 加密开关）
 * - GlobalDropOverlay：拖入文件时的全屏投放提示（所有标签页可见）
 * - UploadQueuePanel：右下角队列面板（并发数、逐文件状态、停止/关闭）
 *
 * 状态与调度全在 useUploadQueue（UploadQueueProvider），本文件只负责渲染。
 */
import * as React from "react";
import {
  CircleCheck,
  CircleX,
  FolderOpen,
  Loader2,
  Lock,
  Square,
  UploadCloud,
  X,
} from "lucide-react";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Progress } from "@/components/ui/progress";
import { ScrollArea } from "@/components/ui/scroll-area";
import { Switch } from "@/components/ui/switch";
import { formatBytes } from "@/lib/format";
import { useUploadQueue, type ItemState } from "@/lib/upload-queue";
import { cn } from "@/lib/utils";

const STATE_LABEL: Record<ItemState, string> = {
  pending: "排队",
  staging: "暂存",
  uploading: "上传中",
  done: "完成",
  skipped: "跳过",
  failed: "失败",
  cancelled: "已停止",
};

function variantOf(s: ItemState): "default" | "secondary" | "destructive" | "outline" | "success" | "muted" {
  if (s === "done") return "success";
  if (s === "failed") return "destructive";
  if (s === "skipped" || s === "cancelled") return "muted";
  if (s === "uploading") return "secondary";
  return "outline";
}

/** 文件页的常驻可见入口：默认就显示，不靠用户「猜这里能拖」 */
export function DropUpload({ children }: { children: React.ReactNode }) {
  const {
    destDir,
    encrypt,
    setEncrypt,
    passphrase,
    setPassphrase,
    enqueueFiles,
  } = useUploadQueue();
  const fileRef = React.useRef<HTMLInputElement>(null);
  const dirRef = React.useRef<HTMLInputElement>(null);

  return (
    <div className="relative flex min-h-0 flex-1 flex-col">
      <div className="flex flex-wrap items-center gap-x-3 gap-y-1.5 border-b bg-muted/20 px-4 py-1.5 text-xs">
        <div className="flex min-w-0 items-center gap-1.5 text-muted-foreground">
          <UploadCloud className="size-3.5 shrink-0 text-primary" />
          <span className="whitespace-nowrap">把文件或文件夹拖到任意位置即可上传</span>
        </div>
        <span className="min-w-0 truncate font-mono text-[11px]" title={destDir}>
          目标：{destDir}
        </span>
        <label className="ml-auto flex cursor-pointer items-center gap-1.5 whitespace-nowrap">
          <Switch checked={encrypt} onCheckedChange={setEncrypt} />
          <Lock className="size-3 text-primary" />
          <span>上传前加密</span>
        </label>
        {encrypt && (
          <Input
            type="password"
            value={passphrase}
            onChange={(e) => setPassphrase(e.target.value)}
            placeholder="口令（≥8 位，请在拖入前填好）"
            className="h-7 w-52 text-xs"
            autoComplete="new-password"
          />
        )}
        <Button variant="ghost" size="sm" className="h-7 px-2" onClick={() => fileRef.current?.click()}>
          <UploadCloud className="size-3.5" />
          选择文件
        </Button>
        <Button variant="ghost" size="sm" className="h-7 px-2" onClick={() => dirRef.current?.click()}>
          <FolderOpen className="size-3.5" />
          选择文件夹
        </Button>
        <input
          ref={fileRef}
          type="file"
          multiple
          className="hidden"
          onChange={(e) => {
            enqueueFiles(Array.from(e.target.files ?? []));
            e.target.value = "";
          }}
        />
        <input
          ref={dirRef}
          type="file"
          className="hidden"
          {...({ webkitdirectory: "", directory: "" } as Record<string, string>)}
          onChange={(e) => {
            enqueueFiles(Array.from(e.target.files ?? []));
            e.target.value = "";
          }}
        />
      </div>
      {children}
    </div>
  );
}

/** 全屏投放遮罩：拖到应用任何位置都会出现，松手即上传到当前目录 */
export function GlobalDropOverlay() {
  const { hover, encrypt } = useUploadQueue();
  if (!hover) return null;
  return (
    <div className="pointer-events-none fixed inset-2 z-[100] flex flex-col items-center justify-center gap-2 rounded-2xl border-2 border-dashed border-primary bg-primary/10 text-primary shadow-inner backdrop-blur-sm">
      <UploadCloud className="size-12" />
      <div className="text-lg font-semibold">松手即上传到当前目录</div>
      <div className="text-sm opacity-80">支持整文件夹、保留层级；单文件上限 2 GiB</div>
      {encrypt && (
        <div className="mt-1 flex items-center gap-1.5 rounded-md bg-background/80 px-2 py-1 text-xs">
          <Lock className="size-3.5" />
          上传前加密已开启
        </div>
      )}
    </div>
  );
}

/** 右下角队列面板：并发数可调，逐文件状态与进度 */
export function UploadQueuePanel() {
  const {
    queue,
    percent,
    counts,
    running,
    encrypt,
    concurrency,
    setConcurrency,
    stopAll,
    clearAll,
  } = useUploadQueue();
  if (counts.total === 0) return null;
  const busy = running || queue.some((it) => it.state === "pending" || it.state === "staging" || it.state === "uploading");

  return (
    <div className="fixed bottom-4 right-4 z-50 w-[min(30rem,calc(100%-2rem))] rounded-xl border bg-background/95 p-3 shadow-xl backdrop-blur">
      <div className="flex items-center gap-2">
        <UploadCloud className="size-4 shrink-0 text-primary" />
        <span className="shrink-0 text-sm font-medium">拖拽上传</span>
        {encrypt && (
          <Badge variant="secondary" className="shrink-0 px-1.5 py-0 text-[10px]">
            <Lock className="mr-1 size-3" />加密
          </Badge>
        )}
        <span className="truncate text-xs text-muted-foreground">
          {counts.total - counts.done - counts.skipped - counts.failed}/{counts.total} · 完成 {counts.done} · 跳过 {counts.skipped} · 失败 {counts.failed}
        </span>
        <div className="ml-auto flex shrink-0 items-center gap-1">
          <label className="flex items-center gap-1 text-[11px] text-muted-foreground" title="同时上传的文件数">
            并发
            <select
              value={concurrency}
              onChange={(e) => setConcurrency(Number(e.target.value))}
              className="rounded border bg-background px-1 py-0.5 text-[11px]"
              disabled={busy}
            >
              {[1, 2, 3, 4].map((n) => (
                <option key={n} value={n}>{n}</option>
              ))}
            </select>
          </label>
          {busy ? (
            <Button variant="ghost" size="icon-sm" title="停止队列" onClick={stopAll}>
              <Square className="size-3.5" />
            </Button>
          ) : (
            <Button variant="ghost" size="icon-sm" title="关闭面板" onClick={clearAll}>
              <X className="size-4" />
            </Button>
          )}
        </div>
      </div>
      <Progress value={percent} className="mt-2 h-1.5" />
      <ScrollArea className="mt-2 max-h-52">
        <ul className="space-y-1 pr-2">
          {queue.map((it) => (
            <li
              key={it.id}
              title={it.error ?? it.relPath}
              className="flex items-center gap-2 rounded-md px-2 py-1 text-xs hover:bg-muted/60"
            >
              {it.state === "uploading" || it.state === "staging" || it.state === "pending" ? (
                <Loader2 className="size-3.5 shrink-0 animate-spin text-primary" />
              ) : it.state === "done" ? (
                <CircleCheck className="size-3.5 shrink-0 text-emerald-500" />
              ) : it.state === "failed" ? (
                <CircleX className="size-3.5 shrink-0 text-destructive" />
              ) : (
                <span className="size-3.5 shrink-0 rounded-full border" />
              )}
              <span className="min-w-0 flex-1 truncate">{it.relPath}</span>
              {it.state === "uploading" && it.percent != null && (
                <span className="shrink-0 tabular text-muted-foreground">{it.percent}%</span>
              )}
              <span className="shrink-0 text-muted-foreground">{formatBytes(it.size)}</span>
              <Badge variant={variantOf(it.state)} className={cn("shrink-0 px-1.5 py-0 text-[10px]")}>
                {STATE_LABEL[it.state]}
              </Badge>
            </li>
          ))}
        </ul>
      </ScrollArea>
      <div className="mt-2 text-[11px] text-muted-foreground">
        同名文件自动跳过；缺失的目标目录由后端自动创建。加密口令请自行保管，丢失无法解开。
      </div>
    </div>
  );
}
