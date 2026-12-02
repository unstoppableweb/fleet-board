// The page's one copy and cut handler: a copy whose
// selection holds a sign-in token writes that text with every token redacted
// (`redactText`), as plain text only. The page already shows no token, so
// this only ever steps in for one that slipped through; any other copy is
// the browser's own, HTML flavour included. A selection in a text field (an
// input or a textarea) is redacted the same way (PR #106 gate): a field can
// hold a token the viewer pasted or a pick wrote, and its native copy would
// write it raw; a cut also removes the selection, as the browser would, and
// tells the field's draft. RichInput serialises (and redacts) its own copy;
// any other contenteditable is left alone. In the entry chunk: small.
import { redactText } from "./safeLinks";
import { setClipboardData } from "./egress";

/** Whether `node` is in a form control or an editable region, which copy for themselves. */
function inEditor(node: Node | null | undefined): boolean {
  const element = node instanceof Element ? node : node?.parentElement;
  return element?.closest("input, textarea, select, [contenteditable]:not([contenteditable='false'])") != null;
}

/** A text field (an input that holds text, or a textarea), whose selection the page reads by offsets. */
function textField(node: Element | null): HTMLInputElement | HTMLTextAreaElement | null {
  if (node instanceof HTMLTextAreaElement) return node;
  if (node instanceof HTMLInputElement && node.selectionStart !== null) return node;
  return null;
}

/** Installs the handler on `doc` for `copy` and `cut`. */
export function installCopyRedaction(doc: Document): void {
  const onCopy = (e: ClipboardEvent): void => {
    // An editor's own handler (RichInput) has already written the clipboard.
    if (e.defaultPrevented || e.clipboardData === null) return;
    const field = textField(doc.activeElement);
    if (field !== null) {
      const start = field.selectionStart ?? 0;
      const end = field.selectionEnd ?? start;
      if (start === end) return;
      const text = field.value.slice(start, end);
      const shown = redactText(text);
      // Nothing to redact: the browser's own copy (and cut) runs.
      if (shown === text) return;
      setClipboardData(e.clipboardData, shown);
      e.preventDefault();
      if (e.type === "cut" && !field.readOnly && !field.disabled) {
        // Deleted through the browser's editing, so Undo brings the cut back
        // (Opus N3); it fires `input` itself. Where that
        // command is gone, the selection is removed by hand.
        if (!doc.execCommand("delete")) {
          field.setRangeText("", start, end, "end");
          field.dispatchEvent(new InputEvent("input", { bubbles: true, inputType: "deleteByCut" }));
        }
      }
      return;
    }
    const selection = doc.getSelection();
    if (selection === null || selection.isCollapsed) return;
    if (inEditor(doc.activeElement) || inEditor(selection.anchorNode) || inEditor(selection.focusNode)) return;
    const text = selection.toString();
    const shown = redactText(text);
    // Nothing to redact: the browser's default copy runs.
    if (shown === text) return;
    setClipboardData(e.clipboardData, shown);
    e.preventDefault();
  };
  doc.addEventListener("copy", onCopy);
  doc.addEventListener("cut", onCopy);
}
