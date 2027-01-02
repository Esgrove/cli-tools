/**
 * Reusable modal confirmation dialogs (Trash / Move) and toast notification helpers.
 */

import { escapeHtml } from "./api";

export interface MoveModalResult {
  destinationDir: string;
  overwrite: boolean;
}

/** Displays a short transient toast notification in the bottom-right stack. */
export function showToast(message: string, tone: "info" | "positive" | "warning" | "danger" = "info"): void {
  const stack = document.getElementById("toast-stack");
  if (!stack) {
    return;
  }
  const toast = document.createElement("div");
  toast.className = tone === "info" ? "toast" : `toast toast-${tone}`;
  toast.textContent = message;
  stack.appendChild(toast);
  window.setTimeout(() => {
    toast.remove();
  }, 4200);
}

/** Opens a modal confirmation dialog listing paths to send to the OS trash. */
export function confirmTrashModal(paths: string[]): Promise<boolean> {
  return openModal<boolean>({
    title: `Move ${paths.length} item${paths.length === 1 ? "" : "s"} to Trash`,
    confirmLabel: "Move to Trash",
    confirmDanger: true,
    bodyHtml: `
      <p>The following indexed item${paths.length === 1 ? "" : "s"} will be moved to the operating system Trash (recoverable):</p>
      <ul class="modal-path-list">
        ${paths
          .slice(0, 20)
          .map((item) => `<li title="${escapeHtml(item)}">${escapeHtml(item)}</li>`)
          .join("")}
        ${paths.length > 20 ? `<li>… and ${paths.length - 20} more</li>` : ""}
      </ul>
    `,
    onConfirm: () => true,
    cancelValue: false,
  });
}

/** Opens a modal dialog prompting for destination directory and overwrite preference. */
export function promptMoveModal(paths: string[], defaultDestination = ""): Promise<MoveModalResult | null> {
  return openModal<MoveModalResult | null>({
    title: `Move ${paths.length} item${paths.length === 1 ? "" : "s"}`,
    confirmLabel: "Move Files",
    confirmDanger: false,
    bodyHtml: `
      <p>Move ${paths.length} selected indexed item${paths.length === 1 ? "" : "s"} into an existing destination directory:</p>
      <div class="modal-field">
        <label for="modal-dest-input" class="toolbar-label">Destination directory</label>
        <input
          type="text"
          id="modal-dest-input"
          class="input-control"
          value="${escapeHtml(defaultDestination)}"
          placeholder="/path/to/destination or D:\\Archive"
          required
        >
      </div>
      <div class="modal-field">
        <label class="checkbox-label">
          <input type="checkbox" id="modal-overwrite-input">
          Overwrite existing files with the same name
        </label>
      </div>
      <ul class="modal-path-list">
        ${paths
          .slice(0, 12)
          .map((item) => `<li title="${escapeHtml(item)}">${escapeHtml(item)}</li>`)
          .join("")}
        ${paths.length > 12 ? `<li>… and ${paths.length - 12} more</li>` : ""}
      </ul>
    `,
    onConfirm: (form) => {
      const destInput = form.querySelector<HTMLInputElement>("#modal-dest-input");
      const overwriteInput = form.querySelector<HTMLInputElement>("#modal-overwrite-input");
      const destinationDir = destInput?.value.trim() ?? "";
      if (destinationDir.length === 0) {
        destInput?.focus();
        return null;
      }
      return {
        destinationDir,
        overwrite: overwriteInput?.checked ?? false,
      };
    },
    cancelValue: null,
  });
}

interface ModalSpec<TResult> {
  title: string;
  confirmLabel: string;
  confirmDanger: boolean;
  bodyHtml: string;
  onConfirm: (form: HTMLFormElement) => TResult;
  cancelValue: TResult;
}

/** Whether a dialog is open. All dialogs share one set of elements. */
let isModalOpen = false;

/**
 * Generic promise-based modal driver operating on `#action-modal-backdrop`.
 *
 * Resolves to the cancel value at once while another dialog is open.
 */
function openModal<TResult>(spec: ModalSpec<TResult>): Promise<TResult> {
  const backdrop = document.getElementById("action-modal-backdrop");
  const form = document.getElementById("action-modal-form") as HTMLFormElement | null;
  const titleElement = document.getElementById("modal-title");
  const bodyElement = document.getElementById("modal-body");
  const confirmButton = document.getElementById("modal-confirm");
  const cancelButton = document.getElementById("modal-cancel");
  const closeButton = document.getElementById("modal-close");

  if (isModalOpen || !backdrop || !form || !titleElement || !bodyElement || !confirmButton) {
    return Promise.resolve(spec.cancelValue);
  }

  isModalOpen = true;
  titleElement.textContent = spec.title;
  bodyElement.innerHTML = spec.bodyHtml;
  confirmButton.textContent = spec.confirmLabel;
  confirmButton.classList.toggle("btn-danger", spec.confirmDanger);
  backdrop.classList.remove("hidden");

  const firstInput = bodyElement.querySelector<HTMLInputElement>("input[type='text']");
  (firstInput ?? confirmButton).focus();

  return new Promise<TResult>((resolve) => {
    const cleanup = (result: TResult): void => {
      isModalOpen = false;
      backdrop.classList.add("hidden");
      form.removeEventListener("submit", handleSubmit);
      form.removeEventListener("keydown", handleRepeatedEnter);
      cancelButton?.removeEventListener("click", handleCancel);
      closeButton?.removeEventListener("click", handleCancel);
      backdrop.removeEventListener("click", handleBackdropClick);
      document.removeEventListener("keydown", handleEscape);
      resolve(result);
    };

    const handleSubmit = (event: SubmitEvent): void => {
      event.preventDefault();
      const result = spec.onConfirm(form);
      if (result === null && spec.cancelValue === null) {
        return;
      }
      cleanup(result);
    };

    // The key that opened the dialog may still be held when the confirm button gets the focus.
    const handleRepeatedEnter = (event: KeyboardEvent): void => {
      if (event.key === "Enter" && event.repeat) {
        event.preventDefault();
      }
    };

    const handleCancel = (): void => cleanup(spec.cancelValue);
    const handleBackdropClick = (event: MouseEvent): void => {
      if (event.target === backdrop) {
        cleanup(spec.cancelValue);
      }
    };
    const handleEscape = (event: KeyboardEvent): void => {
      if (event.key === "Escape") {
        cleanup(spec.cancelValue);
      }
    };

    form.addEventListener("submit", handleSubmit);
    form.addEventListener("keydown", handleRepeatedEnter);
    cancelButton?.addEventListener("click", handleCancel);
    closeButton?.addEventListener("click", handleCancel);
    backdrop.addEventListener("click", handleBackdropClick);
    document.addEventListener("keydown", handleEscape);
  });
}
