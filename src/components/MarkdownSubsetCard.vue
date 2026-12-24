<script setup lang="ts">
import { onBeforeUnmount, reactive } from "vue";

/**
 * Markdown 支持子集双栏速查卡（编辑档案弹窗的随笔 / 更新日志与全局便签页 `?` 居中弹层共用）。
 *
 * 语法胶囊与底部 3 个标注块均支持点击一键复制，复制后原地提示并自动恢复。
 * 样式统一写在全局 `src/styles.css`。
 */

const copiedKeys = reactive<Record<string, boolean>>({});
const timers = new Map<string, ReturnType<typeof setTimeout>>();

async function copySyntax(key: string, text: string) {
  try {
    await navigator.clipboard.writeText(text);
  } catch {
    const ta = document.createElement("textarea");
    ta.value = text;
    ta.style.position = "fixed";
    ta.style.opacity = "0";
    document.body.appendChild(ta);
    ta.select();
    document.execCommand("copy");
    ta.remove();
  }
  copiedKeys[key] = true;
  const prev = timers.get(key);
  if (prev) clearTimeout(prev);
  timers.set(
    key,
    setTimeout(() => {
      copiedKeys[key] = false;
      timers.delete(key);
    }, 1200),
  );
}

onBeforeUnmount(() => {
  for (const t of timers.values()) clearTimeout(t);
  timers.clear();
});
</script>

<template>
  <div class="general-md-body">
    <div class="general-md-grid">
      <!-- 左栏：行内语法 -->
      <div class="md-group-panel">
        <div class="md-group-head">
          <span class="md-group-name">行内语法</span>
          <span class="md-group-count">7 项</span>
        </div>
        <div class="md-syntax-rows">
          <div class="md-syntax-row">
            <button
              type="button"
              class="md-copy-pill"
              :class="{ copied: copiedKeys['bold'] }"
              title="点击复制"
              @click="copySyntax('bold', '**重点**')"
            >
              {{ copiedKeys["bold"] ? "✓ 已复制" : "**重点**" }}
            </button>
            <div class="md-desc-col">
              <span class="md-sample"><strong>重点</strong></span>
              <span class="md-sample-sep">·</span>
              <span class="md-usage">剧透警告、关键道具、结论</span>
            </div>
          </div>

          <div class="md-syntax-row">
            <button
              type="button"
              class="md-copy-pill"
              :class="{ copied: copiedKeys['italic'] }"
              title="点击复制"
              @click="copySyntax('italic', '*补充说明*')"
            >
              {{ copiedKeys["italic"] ? "✓ 已复制" : "*补充说明*" }}
            </button>
            <div class="md-desc-col">
              <span class="md-sample"><em>补充说明</em></span>
              <span class="md-sample-sep">·</span>
              <span class="md-usage">角色台词、次要备注</span>
            </div>
          </div>

          <div class="md-syntax-row">
            <button
              type="button"
              class="md-copy-pill"
              :class="{ copied: copiedKeys['strike'] }"
              title="点击复制"
              @click="copySyntax('strike', '~~划掉~~')"
            >
              {{ copiedKeys["strike"] ? "✓ 已复制" : "~~划掉~~" }}
            </button>
            <div class="md-desc-col">
              <span class="md-sample"><del>划掉</del></span>
              <span class="md-sample-sep">·</span>
              <span class="md-usage">吐槽、反悔、推翻旧判断</span>
            </div>
          </div>

          <div class="md-syntax-row">
            <button
              type="button"
              class="md-copy-pill"
              :class="{ copied: copiedKeys['code'] }"
              title="点击复制"
              @click="copySyntax('code', '`Ctrl+F2`')"
            >
              {{ copiedKeys["code"] ? "✓ 已复制" : "`Ctrl+F2`" }}
            </button>
            <div class="md-desc-col">
              <span class="sample-inline-code">Ctrl+F2</span>
              <span class="md-sample-sep">·</span>
              <span class="md-usage">快捷键、存档名、作弊码</span>
            </div>
          </div>

          <div class="md-syntax-row">
            <button
              type="button"
              class="md-copy-pill"
              :class="{ copied: copiedKeys['link'] }"
              title="点击复制"
              @click="copySyntax('link', '[攻略](https://)')"
            >
              {{ copiedKeys["link"] ? "✓ 已复制" : "[攻略](https://…)" }}
            </button>
            <div class="md-desc-col">
              <span class="sample-link">攻略</span>
              <span class="md-sample-sep">·</span>
              <span class="md-usage">外链（详情页系统浏览器打开）</span>
            </div>
          </div>

          <div class="md-syntax-row">
            <button
              type="button"
              class="md-copy-pill"
              :class="{ copied: copiedKeys['url'] }"
              title="点击复制"
              @click="copySyntax('url', 'https://')"
            >
              {{ copiedKeys["url"] ? "✓ 已复制" : "https://…" }}
            </button>
            <div class="md-desc-col">
              <span class="md-usage">裸网址自动成链（仅 http/https）</span>
            </div>
          </div>

          <div class="md-syntax-row">
            <button
              type="button"
              class="md-copy-pill"
              :class="{ copied: copiedKeys['escape'] }"
              title="点击复制"
              @click="copySyntax('escape', '\\*')"
            >
              {{ copiedKeys["escape"] ? "✓ 已复制" : "\\* \\~ \\\\" }}
            </button>
            <div class="md-desc-col">
              <span class="md-sample">* ~ \</span>
              <span class="md-sample-sep">·</span>
              <span class="md-usage">转义符，原样显示符号</span>
            </div>
          </div>
        </div>
      </div>

      <!-- 右栏：块级语法 -->
      <div class="md-group-panel">
        <div class="md-group-head">
          <span class="md-group-name">块级语法（正文可用）</span>
          <span class="md-group-count">8 项</span>
        </div>
        <div class="md-syntax-rows">
          <div class="md-syntax-row">
            <button
              type="button"
              class="md-copy-pill"
              :class="{ copied: copiedKeys['heading'] }"
              title="点击复制"
              @click="copySyntax('heading', '# ')"
            >
              {{ copiedKeys["heading"] ? "✓ 已复制" : "# / ## / ###" }}
            </button>
            <div class="md-desc-col">
              <span class="md-sample"><strong>标题</strong></span>
              <span class="md-sample-sep">·</span>
              <span class="md-usage">一至三级标题（独占一行）</span>
            </div>
          </div>

          <div class="md-syntax-row">
            <button
              type="button"
              class="md-copy-pill"
              :class="{ copied: copiedKeys['fence'] }"
              title="点击复制"
              @click="copySyntax('fence', '```\n\n```')"
            >
              {{ copiedKeys["fence"] ? "✓ 已复制" : "``` 多行 ```" }}
            </button>
            <div class="md-desc-col">
              <span class="md-usage">等宽代码块：配置片段、控制台指令</span>
            </div>
          </div>

          <div class="md-syntax-row">
            <button
              type="button"
              class="md-copy-pill"
              :class="{ copied: copiedKeys['ul'] }"
              title="点击复制"
              @click="copySyntax('ul', '- ')"
            >
              {{ copiedKeys["ul"] ? "✓ 已复制" : "- 条目" }}
            </button>
            <div class="md-desc-col">
              <span class="md-sample">• 条目</span>
              <span class="md-sample-sep">·</span>
              <span class="md-usage">无序列表</span>
            </div>
          </div>

          <div class="md-syntax-row">
            <button
              type="button"
              class="md-copy-pill"
              :class="{ copied: copiedKeys['ol'] }"
              title="点击复制"
              @click="copySyntax('ol', '1. ')"
            >
              {{ copiedKeys["ol"] ? "✓ 已复制" : "1. 步骤" }}
            </button>
            <div class="md-desc-col">
              <span class="md-sample">1. 步骤</span>
              <span class="md-sample-sep">·</span>
              <span class="md-usage">有序列表</span>
            </div>
          </div>

          <div class="md-syntax-row">
            <button
              type="button"
              class="md-copy-pill"
              :class="{ copied: copiedKeys['task'] }"
              title="点击复制"
              @click="copySyntax('task', '- [ ] ')"
            >
              {{ copiedKeys["task"] ? "✓ 已复制" : "- [ ] / - [x]" }}
            </button>
            <div class="md-desc-col">
              <span class="sample-task">☑ 收集进度</span>
              <span class="md-sample-sep">·</span>
              <span class="md-usage">任务清单（只读展示）</span>
            </div>
          </div>

          <div class="md-syntax-row">
            <button
              type="button"
              class="md-copy-pill"
              :class="{ copied: copiedKeys['quote'] }"
              title="点击复制"
              @click="copySyntax('quote', '> ')"
            >
              {{ copiedKeys["quote"] ? "✓ 已复制" : "> 台词或摘录" }}
            </button>
            <div class="md-desc-col">
              <span class="sample-quote">台词摘录</span>
              <span class="md-usage">引用块</span>
            </div>
          </div>

          <div class="md-syntax-row">
            <button
              type="button"
              class="md-copy-pill"
              :class="{ copied: copiedKeys['hr'] }"
              title="点击复制"
              @click="copySyntax('hr', '---')"
            >
              {{ copiedKeys["hr"] ? "✓ 已复制" : "---" }}
            </button>
            <div class="md-desc-col">
              <span class="sample-hr" />
              <span class="md-usage">水平分隔线（独占一行）</span>
            </div>
          </div>

          <div class="md-syntax-row md-syntax-row--callouts">
            <button
              type="button"
              class="md-callout-inline-btn note"
              :class="{ copied: copiedKeys['callout-note'] }"
              title="点击复制"
              @click="copySyntax('callout-note', '> [!NOTE]\n> ')"
            >
              <code>&gt; [!NOTE]</code>
              <span class="callout-title">{{ copiedKeys["callout-note"] ? "✓" : "注意" }}</span>
            </button>
            <button
              type="button"
              class="md-callout-inline-btn tip"
              :class="{ copied: copiedKeys['callout-tip'] }"
              title="点击复制"
              @click="copySyntax('callout-tip', '> [!TIP]\n> ')"
            >
              <code>&gt; [!TIP]</code>
              <span class="callout-title">{{ copiedKeys["callout-tip"] ? "✓" : "提示" }}</span>
            </button>
            <button
              type="button"
              class="md-callout-inline-btn warn"
              :class="{ copied: copiedKeys['callout-warn'] }"
              title="点击复制"
              @click="copySyntax('callout-warn', '> [!WARNING]\n> ')"
            >
              <code>&gt; [!WARNING]</code>
              <span class="callout-title">{{ copiedKeys["callout-warn"] ? "✓" : "警告" }}</span>
            </button>
          </div>
        </div>
      </div>
    </div>

    <div class="general-md-footer">
      <div class="md-footer-col">
        <div class="md-footer-title">隐形体验规则</div>
        <div class="md-rule-list">
          <div class="md-rule-item">
            <span class="md-rule-dot" />
            <span><strong>单回车即换行</strong>：敲一次回车就换行，贴合 txt 习惯，无需行尾双空格。</span>
          </div>
          <div class="md-rule-item">
            <span class="md-rule-dot" />
            <span><strong>关闭不改原文</strong>：关闭段落的 <code>md</code> 开关只切换渲染方式，不剥离已写符号。</span>
          </div>
        </div>
      </div>

      <div class="md-footer-col">
        <div class="md-footer-title">明确不支持（按纯文本原样显示）</div>
        <div class="md-unsupported-chips">
          <span class="md-ban-chip"><code>![]()</code> 走配图与灯箱</span>
          <span class="md-ban-chip"><code>| 表格 |</code> 避免撑乱布局</span>
          <span class="md-ban-chip"><code>&lt;html&gt;</code> 禁用防污染</span>
          <span class="md-ban-chip">公式 / 脚注 / 流程图</span>
        </div>
      </div>
    </div>
  </div>
</template>
