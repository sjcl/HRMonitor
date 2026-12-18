import { useCallback, useEffect, useRef, useState } from "react";
import { toast } from "sonner";

export type CopyState = "idle" | "copied" | "failed";

/**
 * Copy text to the clipboard, toast the outcome, and expose the state so a
 * button can say "コピーしました" in place. A failure (denied permission,
 * insecure context) is reported as one — the text is still on screen to
 * copy by hand.
 */
export function useCopy({
  resetMs = 2000,
  toastOnError = true,
}: {
  resetMs?: number;
  toastOnError?: boolean;
} = {}) {
  const [state, setState] = useState<CopyState>("idle");
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(
    () => () => {
      if (timer.current) clearTimeout(timer.current);
    },
    [],
  );

  const copy = useCallback(
    async (text: string, successMessage = "コピーしました") => {
      if (timer.current) clearTimeout(timer.current);
      try {
        await navigator.clipboard.writeText(text);
        setState("copied");
        toast.success(successMessage);
        timer.current = setTimeout(() => setState("idle"), resetMs);
      } catch {
        setState("failed");
        if (toastOnError) toast.error("クリップボードにコピーできませんでした");
      }
    },
    [resetMs, toastOnError],
  );

  const reset = useCallback(() => setState("idle"), []);

  return { state, copy, reset };
}
