import * as React from "react";
import { toast } from "sonner";
import { Link2, ShieldCheck, Upload as UploadIcon } from "lucide-react";

import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Progress } from "@/components/ui/progress";
import { joinPath } from "@/lib/format";
import { useRunner } from "@/lib/store";
import type { ArgSchema } from "@/lib/types";

/** 从 URL 路径最后一段推测一个默认文件名；失败时返回空串由用户填写。 */
function nameFromUrl(raw: string): string {
  try {
    const u = new URL(raw.trim());
    const last = u.pathname.split("/").filter(Boolean).pop() ?? "";
    return decodeURIComponent(last);
  } catch {
    return "";
  }
}

/**
 * URL 直传：源地址由本地后端流式读取并直接分片上传到夸克，不写入本机磁盘。
 * 未命中秒传时会重新读取同一 URL（后端会校验两次内容摘要一致后才提交）。
 */
export function UploadUrlDialog({
  open,
  onOpenChange,
  dirPath,
  args,
  onDone,
}: {
  open: boolean;
  onOpenChange: (o: boolean) => void;
  dirPath: string;
  args: ArgSchema[];
  onDone: () => void;
}) {
  const { run, progress } = useRunner();
  const [url, setUrl] = React.useState("");
  const [name, setName] = React.useState("");
  const [cookie, setCookie] = React.useState("");
  const [referer, setReferer] = React.useState("");
  const [pending, setPending] = React.useState(false);

  React.useEffect(() => {
    if (open) {
      setUrl("");
      setName("");
      setCookie("");
      setReferer("");
      setPending(false);
    }
  }, [open]);

  const destPath = React.useMemo(() => {
    const n = name.trim();
    return n ? joinPath(dirPath, n) : dirPath;
  }, [dirPath, name]);

  const submit = async () => {
    const u = url.trim();
    const n = name.trim();
    if (!u) {
      toast.error("请填写源文件 URL");
      return;
    }
    if (!n) {
      toast.error("请填写网盘上的文件名");
      return;
    }
    if (n.includes("/") || n.includes("\\")) {
      toast.error("文件名不能包含路径分隔符");
      return;
    }
    const allowed = new Set(args.map((a) => a.name));
    const payload: Record<string, unknown> = {};
    if (allowed.has("url")) payload.url = u;
    if (allowed.has("dest")) payload.dest = destPath;
    if (cookie.trim() && allowed.has("cookie")) payload.cookie = cookie.trim();
    if (referer.trim() && allowed.has("referer")) payload.referer = referer.trim();
    setPending(true);
    try {
      await run("upload-url", payload, "URL 上传 " + n);
      toast.success("上传完成", { description: destPath + " · 未写入本机磁盘" });
      onOpenChange(false);
      onDone();
    } catch (e) {
      toast.error(e instanceof Error ? e.message : String(e));
    } finally {
      setPending(false);
    }
  };

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="sm:max-w-md">
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <Link2 className="size-4" /> URL 直传（不落盘）
          </DialogTitle>
          <DialogDescription className="break-all">目标目录：{dirPath}</DialogDescription>
        </DialogHeader>

        <div className="grid gap-3">
          <div className="grid gap-1.5">
            <label className="text-xs text-muted-foreground">源文件 URL（http / https）</label>
            <Input
              value={url}
              onChange={(e) => {
                const v = e.target.value;
                setUrl(v);
                if (!name.trim()) {
                  const guess = nameFromUrl(v);
                  if (guess) setName(guess);
                }
              }}
              placeholder="https://example.com/file.zip"
              disabled={pending}
            />
          </div>

          <div className="grid gap-1.5">
            <label className="text-xs text-muted-foreground">网盘上的文件名</label>
            <Input
              value={name}
              onChange={(e) => setName(e.target.value)}
              placeholder="file.zip"
              disabled={pending}
            />
            <p className="break-all font-mono text-[11px] text-muted-foreground">{destPath}</p>
          </div>

          <details className="rounded-lg border bg-muted/30 p-2 text-xs">
            <summary className="cursor-pointer text-muted-foreground">
              需要登录态的源站？可选 Cookie / Referer
            </summary>
            <div className="mt-2 grid gap-2">
              <Input
                type="password"
                value={cookie}
                onChange={(e) => setCookie(e.target.value)}
                placeholder="Cookie 请求头（可选，仅本次内存使用）"
                disabled={pending}
                autoComplete="off"
              />
              <Input
                value={referer}
                onChange={(e) => setReferer(e.target.value)}
                placeholder="Referer 请求头（可选）"
                disabled={pending}
              />
              <p className="flex items-start gap-1.5 text-[11px] leading-4 text-muted-foreground">
                <ShieldCheck className="mt-0.5 size-3.5 shrink-0 text-primary/70" />
                Cookie 只用于向源站拉取文件，不会上传到网盘、不会写入本机磁盘或日志。
              </p>
            </div>
          </details>

          <p className="text-[11px] leading-4 text-muted-foreground">
            本地后端直接流式读取源地址并分片上传到夸克，不写本机临时文件。未命中秒传时会读取源地址两次并校验内容一致。
          </p>

          {pending && (
            <div className="grid gap-1">
              <Progress value={progress ?? 10} />
              <p className="text-[11px] text-muted-foreground">正在读取源地址并上传到网盘（不落盘）…</p>
            </div>
          )}
        </div>

        <div className="flex justify-end gap-2">
          <Button variant="outline" onClick={() => onOpenChange(false)} disabled={pending}>
            取消
          </Button>
          <Button onClick={submit} disabled={pending || !url.trim() || !name.trim()}>
            <UploadIcon className="size-4" />
            {pending ? "进行中…" : "开始 URL 上传"}
          </Button>
        </div>
      </DialogContent>
    </Dialog>
  );
}
