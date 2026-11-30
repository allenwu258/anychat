import remarkGfm from 'remark-gfm';
import type { UrlTransform } from 'react-markdown';

export const markdownPlugins = [remarkGfm];

export const markdownUrl: UrlTransform = (url, attribute, node) => {
  if (attribute !== 'href') return '';
  if (/^https?:\/\//i.test(url)) return url;
  const footnote = node.properties.dataFootnoteRef !== undefined || node.properties.dataFootnoteBackref !== undefined;
  return footnote && url.startsWith('#anychat-footnote-') ? url : '';
};
