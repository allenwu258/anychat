import { createHighlighterCore } from 'shiki/core';
import { createJavaScriptRegexEngine } from 'shiki/engine/javascript';
import { maxHighlightSourceLength, maxHighlightTokens } from './highlightProtocol';
import type { HighlightLanguage, HighlightRequest, HighlightResult, HighlightToken } from './highlightProtocol';

const loadLanguage = {
  bash: () => import('shiki/langs/shellscript.mjs'),
  c: () => import('shiki/langs/c.mjs'),
  cpp: () => import('shiki/langs/cpp.mjs'),
  csharp: () => import('shiki/langs/csharp.mjs'),
  css: () => import('shiki/langs/css.mjs'),
  go: () => import('shiki/langs/go.mjs'),
  html: () => import('shiki/langs/html.mjs'),
  java: () => import('shiki/langs/java.mjs'),
  javascript: () => import('shiki/langs/javascript.mjs'),
  json: () => import('shiki/langs/json.mjs'),
  jsonc: () => import('shiki/langs/jsonc.mjs'),
  jsx: () => import('shiki/langs/jsx.mjs'),
  powershell: () => import('shiki/langs/powershell.mjs'),
  python: () => import('shiki/langs/python.mjs'),
  rust: () => import('shiki/langs/rust.mjs'),
  sql: () => import('shiki/langs/sql.mjs'),
  typescript: () => import('shiki/langs/typescript.mjs'),
  tsx: () => import('shiki/langs/tsx.mjs'),
  yaml: () => import('shiki/langs/yaml.mjs'),
} satisfies Record<HighlightLanguage, () => Promise<unknown>>;

const themes = { light: 'github-light', dark: 'github-dark' };
const highlighter = createHighlighterCore({
  engine: createJavaScriptRegexEngine(),
  langs: [],
  themes: [import('shiki/themes/github-light.mjs'), import('shiki/themes/github-dark.mjs')],
});

async function tokenize({ source, language }: HighlightRequest): Promise<HighlightToken[] | null> {
  if (!source || source.length > maxHighlightSourceLength) return null;

  const shiki = await highlighter;
  if (!shiki.getLoadedLanguages().includes(language)) await shiki.loadLanguage(loadLanguage[language]());
  const parts = source.split(/(\r\n|\r|\n)/);
  const lines = shiki.codeToTokensWithThemes(source.replace(/\r\n?/g, '\n'), { lang: language, themes });
  const tokens: HighlightToken[] = [];
  for (const [index, line] of lines.entries()) {
    // Retain source line endings and fall back if a grammar altered the text.
    if (line.map((token) => token.content).join('') !== parts[index * 2]) return null;
    for (const { content, variants } of line) {
      if (content) tokens.push({ content, light: variants.light?.color, dark: variants.dark?.color });
    }
    const ending = parts[index * 2 + 1];
    if (ending) tokens.push({ content: ending });
    if (tokens.length > maxHighlightTokens) return null;
  }
  return lines.length * 2 - 1 === parts.length ? tokens : null;
}

self.onmessage = async ({ data }: MessageEvent<HighlightRequest>) => {
  let tokens: HighlightToken[] | null = null;
  try {
    tokens = await tokenize(data);
  } catch {
    // A language unavailable to this engine is shown as plain source.
  }
  self.postMessage({ id: data.id, tokens } satisfies HighlightResult);
};
