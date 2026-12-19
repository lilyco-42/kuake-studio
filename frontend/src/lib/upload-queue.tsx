/**
 * 全局上传队列：独立于 store.tsx 的全局 run（它的 progress/cancelRef 是单例，
 * 并发上传会互相干扰）。这里直接用 api.ts 的低层函数，每个文件有独立的
 * run session / cancel，因此支持并发、逐文件进度、加密与「任意位置拖拽」。
 *
 * 拖拽监听挂在 window 上，所以任何标签页（文件/分享/回收站/账号/关于）都能拖入。
 * 目标目录由文件页上报，拖入时快照到每个队列项，上传途中切换目录不会漂移。
 */
import * as React from "react";
import { toast } from "sonner";

import { startRun, subscribe, uploadTempRaw } from "@/lib/api";
import { joinPath } from "@/lib/format";
import type { RunEvent } from "@/lib/types";
import {
  collectDroppedFiles,
  collectFromFileList,
  hasDroppedFiles,
  isAbortError,
  isSkippedError,
  type DroppedFile,
} from "@/lib/drop";

export type ItemState =
  | "pending"
  | "staging"
  | "uploading"
  | "done"
  | "skipped"
  | "failed"
  | "cancelled";

export interface QueueItem {
  id: number;
  relPath: string;
  name: string;
  size: number;
  /** 入队那一刻的目标目录，避免上传途中导航导致目标漂移 */
  destDir: string;
  state: ItemState;
  file: File;
  percent: number | null;
  error?: string;
}

interface UploadQueueCtx {
  queue: QueueItem[];
  destDir: string;
  setDestDir: (d: string) => void;
  encrypt: boolean;
  setEncrypt: (v: boolean) => void;
  passphrase: string;
  setPassphrase: (v: string) => void;
  concurrency: number;
  setConcurrency: (n: number) => void;
  hover: boolean;
  running: boolean;
  percent: number;
  counts: {
    total: number;
    /** 已结束的条目数（完成 + 跳过 + 失败 + 已停止），不含排队中 */
    finished: number;
    done: number;
    skipped: number;
    failed: number;
    cancelled: number;
  };
  enqueue: (files: DroppedFile[]) => void;
  enqueueFiles: (files: File[]) => void;
  stopAll: () => void;
  clearAll: () => void;
}

const Ctx = React.createContext<UploadQueueCtx | null>(null);
let nextId = 0;
const sleep = (ms: number) => new Promise<void>((r) => setTimeout(r, ms));
const isActiveState = (s: ItemState) => s === "pending" || s === "staging" || s === "uploading";

export function UploadQueueProvider({ children }: { children: React.ReactNode }) {
  const [queue, setQueue] = React.useState<QueueItem[]>([]);
  const [destDir, setDestDir] = React.useState("/");
  const [encrypt, setEncrypt] = React.useState(false);
  const [passphrase, setPassphrase] = React.useState("");
  const [concurrency, setConcurrency] = React.useState(2);
  const [hover, setHover] = React.useState(false);
  const [running, setRunning] = React.useState(false);

  const itemsRef = React.useRef<QueueItem[]>([]);
  const runningRef = React.useRef(false);
  const stoppedRef = React.useRef(false);
  const controllerRef = React.useRef<AbortController | null>(null);
  const sessionsRef = React.useRef<Map<number, () => Promise<void>>>(new Map());
  const depthRef = React.useRef(0);
  const changedRef = React.useRef(false);
  const mountedRef = React.useRef(true);

  const concurrencyRef = React.useRef(concurrency);
  concurrencyRef.current = concurrency;
  const encryptRef = React.useRef({ encrypt, passphrase });
  encryptRef.current = { encrypt, passphrase };
  const destDirRef = React.useRef(destDir);
  destDirRef.current = destDir;

  React.useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      controllerRef.current?.abort();
      sessionsRef.current.forEach((cancel) => void cancel());
      sessionsRef.current.clear();
    };
  }, []);

  const patch = React.useCallback((id: number, changes: Partial<QueueItem>) => {
    itemsRef.current = itemsRef.current.map((it) => (it.id === id ? { ...it, ...changes } : it));
    if (mountedRef.current) setQueue(itemsRef.current.slice());
  }, []);

  const processOne = React.useCallback(
    async (item: QueueItem): Promise<ItemState> => {
      patch(item.id, { state: "staging", percent: null });
      try {
        const staged = await uploadTempRaw(item.name, item.file, controllerRef.current?.signal);
        if (stoppedRef.current) {
          patch(item.id, { state: "cancelled" });
          return "cancelled";
        }
        patch(item.id, { state: "uploading", percent: 0 });
        const args: Record<string, unknown> = {
          file: staged.path,
          dest: joinPath(item.destDir, item.relPath),
        };
        if (encryptRef.current.encrypt && encryptRef.current.passphrase) {
          args.passphrase = encryptRef.current.passphrase;
        }
        const sid = await startRun("upload", args);
        const handle = subscribe(sid);
        sessionsRef.current.set(item.id, handle.cancel);
        handle.onEvent((e: RunEvent) => {
          if (e.type === "tick") patch(item.id, { percent: e.percent ?? null });
        });
        const env = await handle.done;
        sessionsRef.current.delete(item.id);
        if (stoppedRef.current) {
          patch(item.id, { state: "cancelled" });
          return "cancelled";
        }
        if (!env) throw new Error("上传没有返回结果");
        if (!env.success) throw new Error(env.message || env.code || "上传失败");
        patch(item.id, { state: "done", percent: 100 });
        return "done";
      } catch (e) {
        sessionsRef.current.delete(item.id);
        const msg = e instanceof Error ? e.message : String(e);
        if (stoppedRef.current || isAbortError(e)) {
          patch(item.id, { state: "cancelled" });
          return "cancelled";
        }
        if (isSkippedError(e)) {
          patch(item.id, { state: "skipped", error: msg });
          return "skipped";
        }
        patch(item.id, { state: "failed", error: msg });
        return "failed";
      }
    },
    [patch],
  );

  const pump = React.useCallback(async () => {
    if (runningRef.current) return;
    runningRef.current = true;
    if (mountedRef.current) setRunning(true);
    try {
      for (;;) {
        if (stoppedRef.current || !mountedRef.current) break;
        const active = itemsRef.current.filter((it) =>
          it.state === "staging" || it.state === "uploading",
        ).length;
        if (active >= concurrencyRef.current) {
          await sleep(120);
          continue;
        }
        const next = itemsRef.current.find((it) => it.state === "pending");
        if (!next) {
          if (itemsRef.current.some((it) => isActiveState(it.state))) {
            await sleep(120);
            continue;
          }
          break;
        }
        void processOne(next).then((result) => {
          if (result === "done" || result === "skipped") changedRef.current = true;
        });
      }
    } finally {
      runningRef.current = false;
      if (mountedRef.current) setRunning(false);
    }
    if (changedRef.current) {
      changedRef.current = false;
      window.dispatchEvent(new CustomEvent("kuake-studio:upload-done"));
    }
  }, [processOne]);

  const enqueue = React.useCallback(
    (files: DroppedFile[]) => {
      if (files.length === 0) return;
      if (stoppedRef.current || !controllerRef.current) {
        stoppedRef.current = false;
        controllerRef.current = new AbortController();
      }
      const activePaths = new Set(
        itemsRef.current.filter((it) => isActiveState(it.state)).map((it) => it.relPath),
      );
      const fresh: QueueItem[] = files
        .filter((d) => !activePaths.has(d.relPath))
        .map((d) => ({
          id: ++nextId,
          relPath: d.relPath,
          name: d.name,
          size: d.file.size,
          destDir: destDirRef.current,
          state: "pending",
          file: d.file,
          percent: null,
        }));
      if (fresh.length === 0) return;
      const freshPaths = new Set(fresh.map((it) => it.relPath));
      itemsRef.current = itemsRef.current.filter((it) => !freshPaths.has(it.relPath)).concat(fresh);
      if (mountedRef.current) setQueue(itemsRef.current.slice());
      toast.message("已加入上传队列：" + fresh.length + " 个文件", {
        description: "目标目录 " + destDirRef.current,
      });
      void pump();
    },
    [pump],
  );

  const enqueueFiles = React.useCallback(
    (files: File[]) => enqueue(collectFromFileList(files)),
    [enqueue],
  );

  const stopAll = React.useCallback(() => {
    stoppedRef.current = true;
    controllerRef.current?.abort();
    sessionsRef.current.forEach((cancel) => void cancel());
    sessionsRef.current.clear();
    itemsRef.current = itemsRef.current.map((it) =>
      isActiveState(it.state) ? { ...it, state: "cancelled" } : it,
    );
    if (mountedRef.current) setQueue(itemsRef.current.slice());
    toast.message("已停止上传队列");
  }, []);

  const clearAll = React.useCallback(() => {
    itemsRef.current = [];
    if (mountedRef.current) setQueue([]);
    depthRef.current = 0;
  }, []);

  React.useEffect(() => {
    const onEnter = (e: DragEvent) => {
      if (!hasDroppedFiles(e.dataTransfer)) return;
      e.preventDefault();
      depthRef.current += 1;
      setHover(true);
    };
    const onOver = (e: DragEvent) => {
      if (!hasDroppedFiles(e.dataTransfer)) return;
      e.preventDefault();
      if (e.dataTransfer) e.dataTransfer.dropEffect = "copy";
    };
    const onLeave = (e: DragEvent) => {
      if (!hasDroppedFiles(e.dataTransfer)) return;
      depthRef.current = Math.max(0, depthRef.current - 1);
      if (depthRef.current === 0) setHover(false);
    };
    const onDrop = (e: DragEvent) => {
      if (!hasDroppedFiles(e.dataTransfer)) return;
      e.preventDefault();
      depthRef.current = 0;
      setHover(false);
      const dt = e.dataTransfer;
      void (async () => {
        try {
          enqueue(await collectDroppedFiles(dt));
        } catch (err) {
          toast.error("读取拖拽内容失败：" + (err instanceof Error ? err.message : String(err)));
        }
      })();
    };
    window.addEventListener("dragenter", onEnter);
    window.addEventListener("dragover", onOver);
    window.addEventListener("dragleave", onLeave);
    window.addEventListener("drop", onDrop);
    return () => {
      window.removeEventListener("dragenter", onEnter);
      window.removeEventListener("dragover", onOver);
      window.removeEventListener("dragleave", onLeave);
      window.removeEventListener("drop", onDrop);
    };
  }, [enqueue]);

  const total = queue.length;
  const finished = queue.filter((it) => !isActiveState(it.state)).length;
  const counts = {
    total,
    finished,
    done: queue.filter((it) => it.state === "done").length,
    skipped: queue.filter((it) => it.state === "skipped").length,
    failed: queue.filter((it) => it.state === "failed").length,
    cancelled: queue.filter((it) => it.state === "cancelled").length,
  };
  const percent = total === 0 ? 0 : Math.round((finished / total) * 100);

  const value: UploadQueueCtx = {
    queue,
    destDir,
    setDestDir,
    encrypt,
    setEncrypt,
    passphrase,
    setPassphrase,
    concurrency,
    setConcurrency,
    hover,
    running,
    percent,
    counts,
    enqueue,
    enqueueFiles,
    stopAll,
    clearAll,
  };
  return <Ctx.Provider value={value}>{children}</Ctx.Provider>;
}

export function useUploadQueue(): UploadQueueCtx {
  const v = React.useContext(Ctx);
  if (!v) throw new Error("useUploadQueue 必须在 UploadQueueProvider 内使用");
  return v;
}
