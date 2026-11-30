import { memo } from 'react';

export const HtmlPreviewFrame = memo(function HtmlPreviewFrame({ srcDoc }: { srcDoc: string }) {
  return <iframe className="html-preview-frame" sandbox="" srcDoc={srcDoc}
    referrerPolicy="no-referrer" title="HTML 预览" />;
});
