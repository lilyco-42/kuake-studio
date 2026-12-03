import * as React from "react";
import { createRoot } from "react-dom/client";
import { Toaster } from "sonner";

import App from "@/App";
import { GlobalDropOverlay, UploadQueuePanel } from "@/components/drop-upload";
import { I18nProvider } from "@/lib/i18n";
import { RunnerProvider } from "@/lib/store";
import { UploadQueueProvider } from "@/lib/upload-queue";
import "@/index.css";

const el = document.getElementById("root");
if (!el) throw new Error("找不到 #root");

createRoot(el).render(
  <React.StrictMode>
    <I18nProvider>
      <RunnerProvider>
        <UploadQueueProvider>
          <App />
          <GlobalDropOverlay />
          <UploadQueuePanel />
          <Toaster
            position="bottom-right"
            richColors
            closeButton
            toastOptions={{ style: { fontFamily: "inherit" } }}
          />
        </UploadQueueProvider>
      </RunnerProvider>
    </I18nProvider>
  </React.StrictMode>,
);
