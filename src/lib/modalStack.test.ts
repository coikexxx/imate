import { beforeEach, describe, expect, it } from "vitest";
import {
  isTopModal,
  nextTrappedFocusIndex,
  popModal,
  pushModal,
  resetModalStackForTest,
  shouldCloseTopModal,
} from "./modalStack";

describe("弹窗栈与键盘无障碍焦点控制", () => {
  beforeEach(() => {
    resetModalStackForTest();
  });

  it("嵌套弹窗按栈顶优先响应 Escape，关闭栈顶后恢复下层弹窗为栈顶", () => {
    pushModal("agent-form");
    pushModal("assistant-draft");

    expect(isTopModal("agent-form")).toBe(false);
    expect(isTopModal("assistant-draft")).toBe(true);

    expect(shouldCloseTopModal("agent-form", { key: "Escape", defaultPrevented: false })).toBe(false);
    expect(shouldCloseTopModal("assistant-draft", { key: "Escape", defaultPrevented: false })).toBe(true);

    // 下拉菜单等内部控件已消费 Escape（defaultPrevented）或输入法组词中，不得误关弹窗
    expect(shouldCloseTopModal("assistant-draft", { key: "Escape", defaultPrevented: true })).toBe(false);
    expect(shouldCloseTopModal("assistant-draft", { key: "Escape", defaultPrevented: false, isComposing: true })).toBe(false);

    popModal("assistant-draft");
    expect(isTopModal("agent-form")).toBe(true);
    expect(shouldCloseTopModal("agent-form", { key: "Escape", defaultPrevented: false })).toBe(true);
  });

  it("Tab 与 Shift+Tab 在弹窗首尾焦点间循环包裹，焦点落出弹窗时拉回首尾", () => {
    expect(nextTrappedFocusIndex(0, -1, false)).toBeNull();
    // 焦点在弹窗外（-1）时：正向落回首个元素，反向落回末尾元素
    expect(nextTrappedFocusIndex(4, -1, false)).toBe(0);
    expect(nextTrappedFocusIndex(4, -1, true)).toBe(3);
    // 末尾继续 Tab 回绕到 0，首项 Shift+Tab 回绕到末尾
    expect(nextTrappedFocusIndex(4, 3, false)).toBe(0);
    expect(nextTrappedFocusIndex(4, 0, true)).toBe(3);
    // 中间元素交给浏览器原生移动焦点，不拦截
    expect(nextTrappedFocusIndex(4, 1, false)).toBeNull();
    expect(nextTrappedFocusIndex(4, 2, true)).toBeNull();
  });
});
