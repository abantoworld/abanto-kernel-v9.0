import { Check, Copy, Download, Search } from 'lucide-react';
import { useMemo, useState } from 'react';

interface CodeViewerProps {
  filename: string;
  content: string;
  subtitle?: string;
  onDownload?: () => void;
}

export function CodeViewer({ filename, content, subtitle, onDownload }: CodeViewerProps) {
  const [copied, setCopied] = useState(false);
  const [query, setQuery] = useState('');

  const lines = useMemo(() => content.split('\n'), [content]);

  const matchCount = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return 0;
    let count = 0;
    for (const line of lines) {
      if (line.toLowerCase().includes(q)) count += 1;
    }
    return count;
  }, [lines, query]);

  const handleCopy = async () => {
    try {
      await navigator.clipboard.writeText(content);
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1800);
    } catch {
      setCopied(false);
    }
  };

  const handleLocalDownload = () => {
    if (onDownload) {
      onDownload();
      return;
    }
    const blob = new Blob([content], { type: 'text/plain;charset=utf-8' });
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = filename.split('/').pop() ?? filename;
    document.body.appendChild(a);
    a.click();
    a.remove();
    URL.revokeObjectURL(url);
  };

  const normalizedQuery = query.trim().toLowerCase();

  return (
    <div className="flex flex-col border border-slate-800 bg-slate-950 rounded-lg overflow-hidden">
      <div className="flex flex-wrap items-center justify-between gap-3 px-4 py-3 border-b border-slate-800 bg-slate-900">
        <div className="min-w-0">
          <div className="font-mono text-sm font-medium text-slate-100 truncate">{filename}</div>
          <div className="text-xs text-slate-400 tabular-nums mt-0.5">
            {lines.length.toLocaleString()} lines
            <span aria-hidden="true" className="mx-2 text-slate-600">·</span>
            {new Blob([content]).size.toLocaleString()} bytes
            {subtitle ? (
              <>
                <span aria-hidden="true" className="mx-2 text-slate-600">·</span>
                <span>{subtitle}</span>
              </>
            ) : null}
          </div>
        </div>

        <div className="flex items-center gap-2 shrink-0">
          <label className="relative flex items-center">
            <Search className="w-3.5 h-3.5 text-slate-500 absolute left-2.5 pointer-events-none" />
            <input
              type="text"
              value={query}
              onChange={(e) => setQuery(e.target.value)}
              placeholder="Find in file"
              className="w-40 sm:w-48 pl-8 pr-2.5 py-1.5 text-xs bg-slate-950 border border-slate-700 rounded-md text-slate-200 placeholder:text-slate-500 focus:outline-none focus:border-sky-500"
            />
          </label>
          {normalizedQuery ? (
            <span className="text-xs text-sky-400 font-mono tabular-nums whitespace-nowrap shrink-0">
              {matchCount} hits
            </span>
          ) : null}
          <button
            type="button"
            onClick={handleCopy}
            className="inline-flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium text-slate-200 bg-slate-800 hover:bg-slate-700 border border-slate-700 rounded-md transition-colors whitespace-nowrap shrink-0 cursor-pointer"
          >
            {copied ? <Check className="w-3.5 h-3.5 text-emerald-400" /> : <Copy className="w-3.5 h-3.5" />}
            <span>{copied ? 'Copied' : 'Copy'}</span>
          </button>
          <button
            type="button"
            onClick={handleLocalDownload}
            className="inline-flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium text-slate-950 bg-sky-400 hover:bg-sky-300 rounded-md transition-colors whitespace-nowrap shrink-0 cursor-pointer"
          >
            <Download className="w-3.5 h-3.5" />
            <span>Download</span>
          </button>
        </div>
      </div>

      <div className="overflow-auto max-h-[640px] bg-slate-950">
        <table className="w-full border-collapse font-mono text-xs leading-5">
          <tbody>
            {lines.map((line, index) => {
              const isMatch = normalizedQuery.length > 0 && line.toLowerCase().includes(normalizedQuery);
              return (
                <tr key={index} className={isMatch ? 'bg-sky-500/15' : 'hover:bg-slate-900/60'}>
                  <td className="select-none text-right align-top px-3 py-0 text-slate-600 tabular-nums w-12 border-r border-slate-900">
                    {index + 1}
                  </td>
                  <td className="px-4 py-0 whitespace-pre text-slate-200">{line.length > 0 ? line : ' '}</td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>
    </div>
  );
}
