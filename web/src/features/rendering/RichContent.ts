import { createContext } from 'react';

export type RenderTheme = 'light' | 'dark';
export type HtmlArtifact = { blockId: string; source: string };
export type OpenHtmlArtifact = HtmlArtifact & { trigger: HTMLButtonElement };

export const RenderThemeContext = createContext<RenderTheme>('light');
export const HtmlArtifactContext = createContext<{
  open: (artifact: OpenHtmlArtifact) => void;
  release: (blockId: string, source: string, trigger: HTMLButtonElement) => void;
} | null>(null);
