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
import { useI18n } from "@/lib/i18n";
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
  const { t } = useI18n();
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
      toast.error(t("uploadUrl.needUrl"));
      return;
    }
    if (!n) {
      toast.error(t("uploadUrl.needName"));
      return;
    }
    if (n.includes("/") || n.includes("\\")) {
      toast.error(t("uploadUrl.badName"));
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
      await run("upload-url", payload, t("uploadUrl.runLabel", { name: n }));
      toast.success(t("uploadUrl.done"), { description: t("uploadUrl.doneDescription", { path: destPath }) });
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
            <Link2 className="size-4" /> {t("uploadUrl.title")}
          </DialogTitle>
          <DialogDescription className="break-all">
            {t("uploadUrl.targetDir", { path: dirPath })}
          </DialogDescription>
        </DialogHeader>

        <div className="grid gap-3">
          <div className="grid gap-1.5">
            <label className="text-xs text-muted-foreground">{t("uploadUrl.sourceLabel")}</label>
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
              placeholder={t("uploadUrl.sourcePlaceholder")}
              disabled={pending}
            />
          </div>

          <div className="grid gap-1.5">
            <label className="text-xs text-muted-foreground">{t("uploadUrl.fileName")}</label>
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
              {t("uploadUrl.optionalHeaders")}
            </summary>
            <div className="mt-2 grid gap-2">
              <Input
                type="password"
                value={cookie}
                onChange={(e) => setCookie(e.target.value)}
                placeholder={t("uploadUrl.cookiePlaceholder")}
                disabled={pending}
                autoComplete="off"
              />
              <Input
                value={referer}
                onChange={(e) => setReferer(e.target.value)}
                placeholder={t("uploadUrl.refererPlaceholder")}
                disabled={pending}
              />
              <p className="flex items-start gap-1.5 text-[11px] leading-4 text-muted-foreground">
                <ShieldCheck className="mt-0.5 size-3.5 shrink-0 text-primary/70" />
                {t("uploadUrl.cookieNote")}
              </p>
            </div>
          </details>

          <p className="text-[11px] leading-4 text-muted-foreground">
            {t("uploadUrl.noDiskNote")}
          </p>

          {pending && (
            <div className="grid gap-1">
              <Progress value={progress ?? 10} />
              <p className="text-[11px] text-muted-foreground">{t("uploadUrl.uploading")}</p>
            </div>
          )}
        </div>

        <div className="flex justify-end gap-2">
          <Button variant="outline" onClick={() => onOpenChange(false)} disabled={pending}>
            {t("uploadUrl.cancel")}
          </Button>
          <Button onClick={submit} disabled={pending || !url.trim() || !name.trim()}>
            <UploadIcon className="size-4" />
            {pending ? t("uploadUrl.working") : t("uploadUrl.start")}
          </Button>
        </div>
      </DialogContent>
    </Dialog>
  );
}
