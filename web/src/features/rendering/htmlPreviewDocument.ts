import { parse } from 'parse5';
import type { DefaultTreeAdapterTypes } from 'parse5';
import { filterCss } from './previewCss.ts';

export const maxHtmlSourceLength = 256 * 1024;
export type HtmlPreviewDocument = { title: string; srcDoc: string; filteredResources: boolean };

type Element = DefaultTreeAdapterTypes.Element;
type ChildNode = DefaultTreeAdapterTypes.ChildNode;
const htmlNamespace = 'http://www.w3.org/1999/xhtml';
const voidTags = new Set(['br', 'hr', 'img', 'wbr', 'col']);
const allowedTags = new Set([
  ...voidTags, 'main', 'article', 'section', 'aside', 'header', 'footer', 'nav', 'address', 'div', 'span',
  'h1', 'h2', 'h3', 'h4', 'h5', 'h6', 'p', 'strong', 'em', 'b', 'i', 'u', 's', 'small', 'mark', 'abbr',
  'sub', 'sup', 'bdi', 'bdo', 'time', 'a', 'pre', 'code', 'samp', 'kbd', 'var', 'blockquote', 'q', 'cite',
  'ul', 'ol', 'li', 'dl', 'dt', 'dd', 'figure', 'figcaption', 'details', 'summary', 'table', 'caption',
  'thead', 'tbody', 'tfoot', 'tr', 'td', 'th', 'colgroup', 'progress', 'meter',
]);
const dropContents = new Set([
  'script', 'noscript', 'template', 'iframe', 'object', 'embed', 'applet', 'textarea', 'select', 'datalist',
]);
const commonAttributes = new Set(['id', 'class', 'title', 'lang', 'dir', 'role', 'hidden']);
const elementAttributes: Readonly<Record<string, readonly string[]>> = {
  img: ['alt', 'width', 'height'],
  ol: ['start', 'reversed', 'type'], li: ['value'],
  details: ['open'], time: ['datetime'],
  td: ['colspan', 'rowspan', 'headers'], th: ['colspan', 'rowspan', 'headers', 'scope'],
  col: ['span'], colgroup: ['span'],
  meter: ['min', 'max', 'low', 'high', 'optimum', 'value'], progress: ['max', 'value'],
};
const previewPolicy = "default-src 'none'; style-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none'";

function escapeHtml(value: string): string {
  return value.replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;').replaceAll('"', '&quot;');
}

function isElement(node: ChildNode): node is Element {
  return 'tagName' in node;
}

function textContents(node: Element): string {
  return node.childNodes.map((child) => 'value' in child ? child.value : '').join('');
}

export function buildHtmlPreview(source: string): HtmlPreviewDocument {
  if (source.length > maxHtmlSourceLength) throw new Error('HTML source exceeds the limit');
  const document = parse(source, { scriptingEnabled: true });
  const root = document.childNodes.find((node): node is Element => isElement(node) && node.tagName === 'html');
  if (!root) throw new Error('HTML root missing');
  const head = root.childNodes.find((node): node is Element => isElement(node) && node.tagName === 'head');
  const body = root.childNodes.find((node): node is Element => isElement(node) && node.tagName === 'body');
  const styles: string[] = [];
  let title = '';
  let filteredResources = !body;
  let nodesRemaining = 10_000;
  const markFiltered = () => { filteredResources = true; };

  function attributes(element: Element): string {
    let output = '';
    for (const { name, namespace, value } of element.attrs) {
      if (namespace) {
        markFiltered();
      } else if (name === 'style') {
        const css = filterCss(value, true, markFiltered);
        if (css) output += ' style="' + escapeHtml(css) + '"';
      } else if (commonAttributes.has(name) || /^(?:aria|data)-[a-z\d_-]+$/.test(name)
        || elementAttributes[element.tagName]?.includes(name)
        || (element.tagName === 'img' && name === 'src' && isRasterDataUrl(value))) {
        output += ' ' + name + '="' + escapeHtml(value) + '"';
      } else {
        markFiltered();
      }
    }
    return output;
  }

  function children(element: Element, depth: number): string {
    if (depth > 80) throw new Error('HTML nesting limit');
    return element.childNodes.map((node) => {
      if (--nodesRemaining < 0) throw new Error('HTML node limit');
      if (!isElement(node)) return 'value' in node ? escapeHtml(node.value) : '';
      const tag = node.tagName;
      if (node.namespaceURI !== htmlNamespace || dropContents.has(tag)) {
        markFiltered();
        return '';
      }
      if (tag === 'style') {
        styles.push(filterCss(textContents(node), false, markFiltered));
        return '';
      }
      if (!allowedTags.has(tag)) {
        markFiltered();
        return children(node, depth + 1);
      }
      const opening = '<' + tag + attributes(node) + '>';
      if (voidTags.has(tag)) return opening;
      const content = children(node, depth + 1);
      const padding = tag === 'pre' && content.startsWith('\n') ? '\n' : '';
      return opening + padding + content + '</' + tag + '>';
    }).join('');
  }

  for (const node of head?.childNodes ?? []) {
    if (!isElement(node)) continue;
    if (node.tagName === 'title') title ||= textContents(node).trim().slice(0, 140);
    else if (node.tagName === 'style') styles.push(filterCss(textContents(node), false, markFiltered));
    else if (node.tagName !== 'meta' || node.attrs.some(({ name }) => name === 'http-equiv')) markFiltered();
  }

  const rootAttributes = attributes(root);
  const bodyAttributes = body ? attributes(body) : '';
  const content = body ? children(body, 0) : '';
  const css = styles.length ? '<style>' + styles.join('\n') + '</style>' : '';
  return {
    title: title || 'HTML',
    filteredResources,
    srcDoc: '<!doctype html><html' + rootAttributes + '><head><meta charset="utf-8">'
      + '<meta http-equiv="Content-Security-Policy" content="' + previewPolicy + '">'
      + '<meta name="viewport" content="width=device-width, initial-scale=1">'
      + '<title>' + escapeHtml(title) + '</title>' + css + '</head><body' + bodyAttributes + '>' + content + '</body></html>',
  };
}

function isRasterDataUrl(value: string): boolean {
  return /^data:image\/(?:png|jpe?g|gif|webp|avif);base64,[a-z\d+/]+={0,2}$/i.test(value);
}
