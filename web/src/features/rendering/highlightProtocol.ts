const languages = {
  bash: 'bash', sh: 'bash', shell: 'bash', zsh: 'bash', shellscript: 'bash',
  c: 'c', cpp: 'cpp', 'c++': 'cpp',
  csharp: 'csharp', cs: 'csharp', 'c#': 'csharp',
  css: 'css', go: 'go', golang: 'go',
  html: 'html', htm: 'html',
  java: 'java', javascript: 'javascript', js: 'javascript', mjs: 'javascript', cjs: 'javascript',
  json: 'json', jsonc: 'jsonc', jsx: 'jsx',
  powershell: 'powershell', ps1: 'powershell', pwsh: 'powershell',
  python: 'python', py: 'python',
  rust: 'rust', rs: 'rust', sql: 'sql',
  typescript: 'typescript', ts: 'typescript', tsx: 'tsx',
  yaml: 'yaml', yml: 'yaml',
} as const;

export type HighlightLanguage = (typeof languages)[keyof typeof languages];

export function highlightLanguage(info: string | null): HighlightLanguage | undefined {
  const key = info?.toLowerCase();
  return key && Object.hasOwn(languages, key) ? languages[key as keyof typeof languages] : undefined;
}

export const maxHighlightSourceLength = 16 * 1024;
export const maxHighlightTokens = 3_000;

export type HighlightToken = {
  content: string;
  light?: string;
  dark?: string;
};

export type HighlightRequest = { id: number; source: string; language: HighlightLanguage };
export type HighlightResult = { id: number; tokens: HighlightToken[] | null };
