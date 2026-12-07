//! 公式插入：公式对话框只负责拿到 LaTeX，插入位置由"打开对话框前的选区"决定。
//!
//! 弹窗会抢走焦点，所以必须在按钮 `mousedown`（`.prevent` 保住选区）时把当前
//! Range 存下来。**不用 `execCommand`**：弹窗还开着时 `focus()` 会被
//! focus-trap 挡住，而 `execCommand` 依赖"当前聚焦的可编辑元素"。这里直接改
//! DOM（在保存的 Range 处插一个文本节点），再手动派发 `input` 事件——两个编辑器
//! （ParaEditor / RegionTextEditor）本来就在 `@input` 上做 DOM→store 同步，
//! 所以插入结果与手打一个字完全等价。

export interface SavedSelection {
  host: HTMLElement | null;
  range: Range | null;
}

/** 在 `host` 内捕获当前选区；选区不在 host 内则返回空 Range（插入时落到末尾）。 */
export function captureSelection(host: HTMLElement | null): SavedSelection {
  const sel = window.getSelection();
  if (!host || !sel || sel.rangeCount === 0) {
    return { host, range: null };
  }
  const range = sel.getRangeAt(0);
  if (!host.contains(range.commonAncestorContainer)) {
    return { host, range: null };
  }
  return { host, range: range.cloneRange() };
}

/** 把 `text` 插到保存的选区处（无选区时插到最后一个段落行末尾）。 */
export function insertAtSelection(saved: SavedSelection, text: string): boolean {
  const host = saved.host;
  if (!host || !host.isConnected) return false;

  const range =
    saved.range && host.contains(saved.range.commonAncestorContainer)
      ? saved.range
      : caretAtEnd(host);
  if (!range) return false;

  range.deleteContents();
  const node = document.createTextNode(text);
  range.insertNode(node);
  // 光标落到插入内容之后（继续输入 / 再插公式都接在后面）
  range.setStartAfter(node);
  range.collapse(true);
  const sel = window.getSelection();
  if (sel) {
    sel.removeAllRanges();
    sel.addRange(range);
  }
  host.focus();
  // 编辑器只在 `@input` 上做 DOM→store 同步，不读事件数据，用普通 Event 兼容性最好
  host.dispatchEvent(new Event("input", { bubbles: true }));
  return true;
}

/** 编辑器末尾的空 Range（没有保存选区时的兜底）。 */
function caretAtEnd(host: HTMLElement): Range | null {
  const row =
    host.querySelector<HTMLElement>(":scope > .para-row:last-child") ??
    host.querySelector<HTMLElement>(":scope > .rte-row:last-child");
  const target: Node = row ?? host;
  const range = document.createRange();
  if (target === host) {
    // 空编辑器：与编辑器的空行结构保持一致
    const blank = document.createElement("div");
    blank.className = host.classList.contains("rte") ? "rte-row" : "para-row";
    host.appendChild(blank);
    range.setStart(blank, 0);
  } else {
    range.selectNodeContents(target);
    range.collapse(false);
  }
  range.collapse(false);
  return range;
}
