/**
 * v0.6.0 v3 · 「我的随笔」Markdown 渲染引擎（纯 TypeScript，零第三方依赖）
 *
 * 语法口径来源：`YeonPlans/版本规划/0.6.0/支持子集表.md.md`（唯一口径）。
 * - 行内：符号转义、行内代码、粗体、斜体、删除线、链接（仅放行 http/https）
 * - 块级：围栏代码块、分隔线、引用、标注块（NOTE / TIP / WARNING）、无序列表、有序列表、任务清单
 * - 隐形规则：单回车即换行；不解析 `#` 标题、`![]()` 图片、表格与任何原始 HTML
 *
 * 安全模型：所有用户文本先做 HTML 实体转义，再基于「占位 token + 末尾还原」拼装标签；
 * 行内代码 / 链接 / 转义符号在转义前占位，因此它们内部的符号不会被二次解析，
 * 用户输入的 `<`、`>`、`"` 永远不会变成可执行标签（防 XSS 与样式污染）。
 */

/** 子集条目（设置页「常规」Tab 速查表与编辑弹窗 `?` 浮层共用） */
export interface MarkdownSubsetItem {
  /** 写法（原样展示，不参与渲染） */
  syntax: string;
  /** 用途说明 */
  usage: string;
}

export interface MarkdownSubsetHints {
  /** 行内语法 */
  inline: MarkdownSubsetItem[];
  /** 块级语法 */
  block: MarkdownSubsetItem[];
  /** 隐形体验规则 */
  rules: string[];
  /** 明确不支持（按纯文本显示） */
  unsupported: string[];
}

export const MARKDOWN_SUBSET_HINTS: MarkdownSubsetHints = {
  inline: [
    { syntax: "**重点**", usage: "加粗：剧透警告、关键道具、核心结论" },
    { syntax: "*补充说明*", usage: "斜体：角色台词、内心 OS、次要备注" },
    { syntax: "~~划掉~~", usage: "删除线：吐槽、反悔、推翻旧判断" },
    { syntax: "`Ctrl+F2`", usage: "行内代码：快捷键、存档文件名、作弊码" },
    { syntax: "[攻略](https://…)", usage: "链接：Wiki / 攻略站 / Mod 页（系统浏览器打开）" },
    { syntax: "https://…", usage: "裸网址自动成链（仅 http / https）" },
    { syntax: "\\* \\~ \\\\", usage: "符号转义：原样显示被占用的符号" },
  ],
  block: [
    { syntax: "# / ## / ### 标题", usage: "一级 / 二级 / 三级标题（独占一行，按字号区分层级）" },
    { syntax: "```", usage: "代码块：配置文件片段、多行控制台指令" },
    { syntax: "- 条目", usage: "无序列表" },
    { syntax: "1. 步骤", usage: "有序列表" },
    { syntax: "- [ ] / - [x]", usage: "任务清单（只读展示）" },
    { syntax: "> 台词或摘录", usage: "引用：左侧竖线灰块" },
    { syntax: "> [!NOTE] / [!TIP] / [!WARNING]", usage: "标注块：蓝 / 绿 / 黄三色提示框" },
    { syntax: "---", usage: "分隔线（独占一行）" },
  ],
  rules: [
    "单回车即换行：敲一次回车就换行，不用在行尾打两个空格。",
    "关闭 md 开关只切换渲染方式，不会改写或剥离已写的符号。",
  ],
  unsupported: [
    "![]() 图片：配图统一走段落/日志插图与灯箱",
    "| a | b | 表格：手敲表格容易撑乱布局",
    "原始 HTML（如 <b>、<div>）：一律按普通文本转义显示",
    "数学公式 / 脚注 / 流程图等重度扩展",
  ],
};

// ---------------------------------------------------------------------------
// 内部实现
// ---------------------------------------------------------------------------

/** 占位 token 的定界符：用户文本里极不可能出现的控制字符 */
const TOKEN_OPEN = "\u0000";
const TOKEN_CLOSE = "\u0001";

/** 标注块类型 → 标题文案 */
const CALLOUT_TITLES: Record<string, string> = {
  note: "注意",
  tip: "提示",
  warning: "警告",
};

function escapeHtml(text: string): string {
  return text
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

/** 入口清洗：统一换行符，剔除可能与占位 token 冲突的控制字符 */
function normalizeInput(raw: string | null | undefined): string {
  return (raw ?? "").replace(/\r\n?/g, "\n").replace(/[\u0000\u0001]/g, "");
}

/** 只放行 http / https 绝对地址（其余一律不成链） */
function normalizeExternalUrl(raw: string): string | null {
  const url = raw.trim();
  return /^https?:\/\//i.test(url) ? url : null;
}

/** 行内渲染：符号转义、行内代码、链接、裸网址、粗体 / 斜体 / 删除线 */
function renderInline(raw: string): string {
  const tokens: string[] = [];
  const stash = (html: string): string => {
    const index = tokens.push(html) - 1;
    return `${TOKEN_OPEN}${index}${TOKEN_CLOSE}`;
  };

  let text = normalizeInput(raw);

  // 1) 行内代码：内容整体转义后包 <code>，内部不再解析任何语法
  text = text.replace(
    /`([^`\n]+)`/g,
    (_whole, code: string) => stash(`<code class="md-render-code">${escapeHtml(code)}</code>`),
  );

  // 1.1) 图片语法整体按纯文本占位（子集明确禁用 `![]()`，连其中的网址也不得成链）
  text = text.replace(/!\[[^\]\n]*\]\([^)\s]+\)/g, (whole: string) => stash(escapeHtml(whole)));

  // 2) 链接 [文案](https://…)：文案同样转义，URL 仅放行 http/https。
  //    前置断言排除 `![…](…)`，确保图片语法整体按纯文本显示、不会退化成链接。
  text = text.replace(
    /(?<!!)\[([^\]\n]+)\]\(([^)\s]+)\)/g,
    (whole, label: string, url: string) => {
      const href = normalizeExternalUrl(url);
      if (!href) return whole;
      const safeHref = escapeHtml(href);
      return stash(
        `<a class="md-render-link" data-external-url="${safeHref}" href="${safeHref}">${escapeHtml(
          label,
        )}</a>`,
      );
    },
  );

  // 3) 裸网址自动成链（结尾的中英文标点归还给正文）
  text = text.replace(/https?:\/\/[^\s<>\u0000\u0001]+/gi, (match: string) => {
    let url = match;
    let trailing = "";
    const tail = url.match(/[.,;:!?'"）)\]】》…。，、；：！？]+$/);
    if (tail) {
      trailing = tail[0];
      url = url.slice(0, url.length - trailing.length);
    }
    const href = normalizeExternalUrl(url);
    if (!href) return match;
    const safeHref = escapeHtml(href);
    return (
      stash(
        `<a class="md-render-link" data-external-url="${safeHref}" href="${safeHref}">${escapeHtml(
          url,
        )}</a>`,
      ) + trailing
    );
  });

  // 4) 剩余文本统一转义（此后不会再出现用户输入的原始 HTML）
  text = escapeHtml(text);

  // 5) 符号转义：`\*` / `\~` / `\\` 等 → 原样符号（占位，避免被后续语法消费）
  text = text.replace(/\\([\\`*~[\]()<>#|+\-])/g, (_whole, char: string) =>
    stash(escapeHtml(char)),
  );

  // 6) 删除线 → 粗体 → 斜体（顺序固定：粗体先于斜体，避免 `**` 被单个 `*` 吃掉）
  text = text.replace(/~~([^~\n]+?)~~/g, "<del>$1</del>");
  text = text.replace(/\*\*([^*\n]+?)\*\*/g, "<strong>$1</strong>");
  text = text.replace(/\*([^*\n]+?)\*/g, "<em>$1</em>");

  // 7) 还原占位 token（行内代码 / 链接 / 转义符号）
  const restored = text.replace(new RegExp(`${TOKEN_OPEN}(\\d+)${TOKEN_CLOSE}`, "g"), (_m, i) => {
    return tokens[Number(i)] ?? "";
  });
  // 防御：任何残留的定界符一律剔除，确保输出不含控制字符
  return restored.replace(/[\u0000\u0001]/g, "");
}

/** 引用 / 标注块渲染 */
function renderQuote(lines: string[]): string {
  const first = lines[0] ?? "";
  const marker = first.match(/^\[!(NOTE|TIP|WARNING)\]\s*(.*)$/i);
  if (marker) {
    const kind = (marker[1] ?? "").toLowerCase();
    const title = CALLOUT_TITLES[kind] ?? kind.toUpperCase();
    const body = [marker[2] ?? "", ...lines.slice(1)].filter((line) => line.trim() !== "");
    const bodyHtml = body.map((line) => renderInline(line)).join("<br>");
    return `<div class="md-callout md-callout--${kind}"><div class="md-callout-title">${title}</div><div class="md-callout-body">${bodyHtml}</div></div>`;
  }
  return `<blockquote class="md-render-quote">${lines.map((line) => renderInline(line)).join("<br>")}</blockquote>`;
}

/**
 * 渲染「我的随笔」正文（块级 + 行内子集）。
 * 关闭 md 开关时不要调用本函数，直接按纯文本展示即可。
 */
export function renderNoteBody(raw: string): string {
  const lines = normalizeInput(raw).split("\n");
  const html: string[] = [];
  let paragraph: string[] = [];
  let index = 0;

  const flushParagraph = (): void => {
    if (paragraph.length === 0) return;
    html.push(`<p class="md-render-para">${paragraph.join("<br>")}</p>`);
    paragraph = [];
  };

  while (index < lines.length) {
    const line = lines[index] ?? "";
    const trimmed = line.trim();

    // 空行：结束当前段落（连续空行不产生额外换行）
    if (trimmed === "") {
      flushParagraph();
      index += 1;
      continue;
    }

    // 围栏代码块（未闭合则吞到结尾，按纯文本展示）
    if (trimmed.startsWith("```")) {
      flushParagraph();
      index += 1;
      const code: string[] = [];
      while (index < lines.length && !(lines[index] ?? "").trim().startsWith("```")) {
        code.push(lines[index] ?? "");
        index += 1;
      }
      if (index < lines.length) index += 1;
      html.push(`<pre class="md-code-block"><code>${escapeHtml(code.join("\n"))}</code></pre>`);
      continue;
    }

    // 分隔线（独占一行的 3 个及以上连字符）
    if (/^-{3,}$/.test(trimmed)) {
      flushParagraph();
      html.push('<hr class="md-render-hr">');
      index += 1;
      continue;
    }

    // 块级标题：# / ## / ###（仅支持 1~3 级，不加左侧竖条以区分段落小标题）
    const headingMatch = trimmed.match(/^(#{1,3})\s+(.+)$/);
    if (headingMatch) {
      flushParagraph();
      const level = headingMatch[1]?.length ?? 1;
      html.push(`<h${level} class="md-render-h${level}">${renderInline(headingMatch[2] ?? "")}</h${level}>`);
      index += 1;
      continue;
    }

    // 引用 / 标注块：连续 `>` 行合并
    if (/^>/.test(trimmed)) {
      flushParagraph();
      const quoted: string[] = [];
      while (index < lines.length && /^>/.test((lines[index] ?? "").trim())) {
        quoted.push((lines[index] ?? "").trim().replace(/^>\s?/, ""));
        index += 1;
      }
      html.push(renderQuote(quoted));
      continue;
    }

    // 任务清单（只读展示）：必须先于无序列表判断
    if (/^-\s+\[[ xX]\]\s+/.test(trimmed)) {
      flushParagraph();
      const items: string[] = [];
      let task = trimmed.match(/^-\s+\[([ xX])\]\s+(.*)$/);
      while (task) {
        const checked = (task[1] ?? "").toLowerCase() === "x";
        items.push(
          `<li class="md-task-item${checked ? " is-checked" : ""}"><span class="md-task-box" aria-hidden="true">${
            checked ? "☑" : "☐"
          }</span><span class="md-task-text">${renderInline(task[2] ?? "")}</span></li>`,
        );
        index += 1;
        task = index < lines.length ? (lines[index] ?? "").trim().match(/^-\s+\[([ xX])\]\s+(.*)$/) : null;
      }
      html.push(`<ul class="md-task-list">${items.join("")}</ul>`);
      continue;
    }

    // 无序列表
    if (/^-\s+/.test(trimmed)) {
      flushParagraph();
      const items: string[] = [];
      while (index < lines.length && /^-\s+/.test((lines[index] ?? "").trim())) {
        const item = (lines[index] ?? "").trim().replace(/^-\s+/, "");
        items.push(`<li>${renderInline(item)}</li>`);
        index += 1;
      }
      html.push(`<ul class="md-render-list">${items.join("")}</ul>`);
      continue;
    }

    // 有序列表
    if (/^\d+\.\s+/.test(trimmed)) {
      flushParagraph();
      const items: string[] = [];
      while (index < lines.length && /^\d+\.\s+/.test((lines[index] ?? "").trim())) {
        const item = (lines[index] ?? "").trim().replace(/^\d+\.\s+/, "");
        items.push(`<li>${renderInline(item)}</li>`);
        index += 1;
      }
      html.push(`<ol class="md-render-list">${items.join("")}</ol>`);
      continue;
    }

    // 普通行：保留单换行（块内不解析块级语法）
    paragraph.push(renderInline(trimmed));
    index += 1;
  }

  flushParagraph();
  return html.join("\n");
}

/**
 * 渲染「我的随笔」段落小标题（仅行内语法；列表 / 代码块 / 引用 / 分隔线等块级语法按原文显示）。
 */
export function renderNoteHeading(raw: string): string {
  const text = normalizeInput(raw).trim();
  if (!text) return "";
  return renderInline(text.replace(/\n+/g, " "));
}
