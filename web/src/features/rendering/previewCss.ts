import { generate, parse, walk } from 'css-tree';
import type { CssNode, List } from 'css-tree';

const groupRules = new Set(['media', 'supports', 'container', 'layer', 'keyframes', '-webkit-keyframes']);
const functions = new Set([
  'calc', 'min', 'max', 'clamp', 'var', 'env', 'rgb', 'rgba', 'hsl', 'hsla', 'hwb', 'lab', 'lch',
  'oklab', 'oklch', 'color', 'color-mix', 'light-dark', 'linear-gradient', 'radial-gradient', 'conic-gradient',
  'repeating-linear-gradient', 'repeating-radial-gradient', 'repeating-conic-gradient', 'repeat', 'minmax',
  'fit-content', 'translate', 'translatex', 'translatey', 'translatez', 'translate3d', 'scale', 'scalex',
  'scaley', 'scalez', 'scale3d', 'rotate', 'rotatex', 'rotatey', 'rotatez', 'rotate3d', 'skew', 'skewx',
  'skewy', 'matrix', 'matrix3d', 'perspective', 'cubic-bezier', 'steps', 'blur', 'brightness', 'contrast',
  'drop-shadow', 'grayscale', 'hue-rotate', 'invert', 'opacity', 'saturate', 'sepia', 'circle', 'ellipse',
  'inset', 'polygon', 'counter', 'counters',
]);

function safeTree(tree: CssNode, declarationValue: boolean): boolean {
  let safe = true;
  walk(tree, (node) => {
    if (node.type === 'Raw' || node.type === 'Url'
      || (declarationValue && node.type === 'Function' && !functions.has(node.name.toLowerCase()))) safe = false;
  });
  return safe;
}

export function filterCss(source: string, inline: boolean, onFiltered: () => void): string {
  function filterChildren(children: List<CssNode>, depth: number): List<CssNode> {
    if (depth > 24) throw new Error('CSS nesting limit');
    return children.filter((node) => {
      if (node.type === 'Declaration') {
        const name = node.property.toLowerCase();
        if (/^(?:--[\w-]+|-webkit-[\w-]+|[a-z][\w-]*)$/.test(name) && name !== 'behavior'
          && safeTree(node.value, true)) return true;
      } else if (node.type === 'Rule' && safeTree(node.prelude, false)) {
        node.block.children = filterChildren(node.block.children, depth + 1);
        return true;
      } else if (node.type === 'Atrule' && node.block && node.prelude
        && groupRules.has(node.name.toLowerCase()) && safeTree(node.prelude, false)) {
        node.block.children = filterChildren(node.block.children, depth + 1);
        return true;
      }
      onFiltered();
      return false;
    });
  }

  try {
    const tree = parse(source, { context: inline ? 'declarationList' : 'stylesheet', parseCustomProperty: true, onParseError: onFiltered });
    if (tree.type === 'DeclarationList' || tree.type === 'StyleSheet') {
      tree.children = filterChildren(tree.children, 0);
      const css = generate(tree);
      // Style elements are HTML raw text. Reject any sequence that can close the host element.
      if (inline || !/<\/style(?=[\t\n\f\r />])/i.test(css)) return css;
    }
  } catch {
    // Unparseable styles leave the surrounding document intact.
  }
  onFiltered();
  return '';
}
