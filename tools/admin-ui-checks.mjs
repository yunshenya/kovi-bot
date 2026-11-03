// 后台前端的几处「文案/缓存/身份」不变式检查。
//
// 后台是没有构建链的原生 JS（`plugins/model/src/admin/assets/app.js`，浏览器里以
// IIFE 运行），拿不到 Rust 侧的单元测试。这里把几个曾经出过问题、又完全由前端决定
// 对错的地方钉住：图谱节点身份、翻页条、列表缓存失效、按钮字面、统计降级显示。
//
// 用法：node tools/admin-ui-checks.mjs（无依赖，退出码非 0 表示有检查失败）

import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, join } from 'node:path';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const source = readFileSync(
  join(root, 'plugins/model/src/admin/assets/app.js'),
  'utf8',
);

/** 取出一条以 `;` 结尾的语句（括号配平后截断）。 */
function statement(marker) {
  const start = source.indexOf(marker);
  if (start < 0) throw new Error(`找不到: ${marker}`);
  let depth = 0;
  let seen = false;
  for (let i = start; i < source.length; i += 1) {
    const ch = source[i];
    if (ch === '{' || ch === '(' || ch === '[') {
      depth += 1;
      seen = true;
    } else if (ch === '}' || ch === ')' || ch === ']') {
      depth -= 1;
    } else if (ch === ';' && seen && depth === 0) {
      return source.slice(start, i + 1);
    }
  }
  throw new Error(`语句没有结束: ${marker}`);
}

/** 取出一个以 `}` 结尾的函数声明（函数声明不带分号）。
 *
 *  注意参数表里的解构也算括号：要从参数表结束之后的那个 `{` 开始配对，否则
 *  `function f(a, { b })` 会被当成"函数体只有一行"。 */
function block(marker) {
  const start = source.indexOf(marker);
  if (start < 0) throw new Error(`找不到: ${marker}`);
  let index = source.indexOf('(', start);
  let parens = 0;
  for (; index < source.length; index += 1) {
    if (source[index] === '(') parens += 1;
    else if (source[index] === ')') {
      parens -= 1;
      if (parens === 0) break;
    }
  }
  const open = source.indexOf('{', index);
  let depth = 0;
  for (let i = open; i < source.length; i += 1) {
    if (source[i] === '{') depth += 1;
    else if (source[i] === '}') {
      depth -= 1;
      if (depth === 0) return source.slice(start, i + 1);
    }
  }
  throw new Error(`括号不配对: ${marker}`);
}

/** 极小的 h() 替身：保留标签、属性、文本与 append。 */
function makeH() {
  return (tag, attrs, ...children) => {
    const node = {
      tag,
      attrs: attrs || {},
      children: children
        .flat()
        .filter((child) => child !== null && child !== undefined),
      append(child) {
        node.children.push(child);
        return node;
      },
    };
    return node;
  };
}

const textOf = (node) =>
  typeof node === 'string'
    ? node
    : `${node.attrs.text || ''}${node.children.map(textOf).join('')}`;
const nodesOf = (node) =>
  typeof node === 'string'
    ? []
    : [node, ...node.children.flatMap((child) => nodesOf(child))];
const buttonsOf = (node) => nodesOf(node).filter((item) => item.tag === 'button');

let failures = 0;
/** 异步检查也要等：`check` 里跑的断言可能 await，漏等就等于没检查。 */
async function check(name, fn) {
  try {
    await fn();
    console.log(`ok   ${name}`);
  } catch (error) {
    failures += 1;
    console.log(`FAIL ${name}: ${error.message}`);
  }
}
function assert(condition, message) {
  if (!condition) throw new Error(message);
}

// ── 1. 图谱节点身份：跨类型同 id 不能撞车 ─────────────────────────
{
  await check('单节折叠会同步「全部展开/折叠」按钮字面', () => {
    const setOpen = block('const setOpen = (open, remember = true) => {');
    assert(
      setOpen.indexOf('syncExpandButton()') > setOpen.indexOf('config.expanded.add'),
      'setOpen 改完展开集合后没有同步按钮字面',
    );
    const config = { expandButton: { textContent: '' }, expanded: new Set() };
    const sync = new Function(
      'config',
      `${block('function syncExpandButton()')}\nreturn syncExpandButton;`,
    )(config);
    sync();
    assert(config.expandButton.textContent === '全部展开', '空集合应写「全部展开」');
    config.expanded.add('mood');
    sync();
    assert(config.expandButton.textContent === '全部折叠', '有展开节应写「全部折叠」');
  });
}

// ── 5. 统计降级显示 ─────────────────────────────────────────────
{
  const built = new Function(
    'h',
    `${statement('const statNumber =')}
     ${block('function deltaLine(')}
     ${block('function renderStatCards(')}
     return { statNumber, renderStatCards };`,
  )(makeH());
  const { statNumber, renderStatCards } = built;

  await check('统计：查不出来画「—」并给出降级提示，0 仍然是 0', () => {
    assert(statNumber(null) === '—' && statNumber(undefined) === '—', 'null 应画成 —');
    assert(statNumber(0) === '0', '0 必须还是 0');
    const healthy = renderStatCards({ total: 3, people: 2, conversations: 1, by_kind: {}, week: {} });
    assert(!textOf(healthy).includes('部分统计不可用'), '完整统计不该出现降级提示');
    const degraded = renderStatCards({
      total: 3,
      people: null,
      conversations: null,
      by_kind: {},
      week: {},
      partial_errors: ['人物计数不可用'],
    });
    const rendered = textOf(degraded);
    assert(rendered.includes('—'), `查不出来的项应画成 —：${rendered}`);
    assert(
      rendered.includes('部分统计不可用') && rendered.includes('人物计数不可用'),
      `降级提示要带上具体项：${rendered}`,
    );
  });
}

console.log(failures === 0 ? '\n全部通过' : `\n${failures} 项失败`);
process.exit(failures === 0 ? 0 : 1);
