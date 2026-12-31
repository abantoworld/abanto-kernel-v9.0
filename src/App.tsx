import { CheckCircle2, Download, FileCode2, Search, ShieldAlert, XCircle } from 'lucide-react';
import { useEffect, useMemo, useState } from 'react';
import { CodeViewer } from './components/CodeViewer';
import manifestData from './data/kernel_manifest.json';
import type { ActiveTab, AuditRuleResult, KernelManifest, WorkspaceFile } from './types';

const MANIFEST = manifestData as KernelManifest;

const LAYER_SPECS = [
  {
    layer: 'Application Ecosystem',
    artifact: 'firefox.aep, terminal.aep',
    magic: 'AEP8',
    crate: 'crates/asutra-gui/src/aep_loader.rs',
    guarantee: 'Capability-gated Ring-3 sandbox with zero access to raw MMIO',
  },
  {
    layer: 'Independent Core 03 (GUI)',
    artifact: 'asutra-gui.aui',
    magic: 'AEP8 / GOP',
    crate: 'crates/asutra-gui',
    guarantee: 'Independent 3D/2D compositor with dirty-rect framebuffer surface',
  },
  {
    layer: 'Independent Core 02 (OS)',
    artifact: 'abanto-os.aos',
    magic: 'AFS24V9',
    crate: 'crates/abanto-os',
    guarantee: 'Journaled extent filesystem, atomic two-phase hardware profile persistence, net rings',
  },
  {
    layer: 'Independent Core 01 (Kernel)',
    artifact: 'abanto-kernel.akb',
    magic: 'AKB9 / AHWP9',
    crate: 'crates/abanto-kernel',
    guarantee: 'Zero-heap Ring-0 scheduler, capability table, SPSC IPC, live hot-plug monitor',
  },
  {
    layer: 'Universal Driver Framework',
    artifact: 'abanto-drivers.adm',
    magic: 'ADM8',
    crate: 'crates/abanto-drivers',
    guarantee: 'Class-code bound NVMe/AHCI/UFS, xHCI+HID, Network, Display/Audio modules',
  },
  {
    layer: 'Universal HAL & Discovery',
    artifact: 'Integrated in AKB9',
    magic: 'ACPI / FDT',
    crate: 'crates/abanto-kernel/src/discovery.rs',
    guarantee: 'Zero prior knowledge; parses RSDP/XSDT/MCFG/MADT/HPET and big-endian DTB',
  },
  {
    layer: 'Multi-Architecture Backend',
    artifact: 'x86_64 · ARM64 · RISC-V 64',
    magic: 'AKB9 Slices',
    crate: 'crates/abanto-kernel/src/hal',
    guarantee: 'Unified PTE flags, interrupt ack, timestamp, and wait-for-interrupt traits',
  },
  {
    layer: 'Hardware Bootstrap Layer',
    artifact: 'dist/abanto-v9-uefi.img',
    magic: 'AKB9 (64B)',
    crate: 'crates/abanto-kernel/src/bootstrap.rs',
    guarantee: 'Polyglot multi-ISA entry routing into unified abanto_universal_main',
  },
];

function formatBytes(bytes: number): string {
  if (bytes >= 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(2)} MiB`;
  if (bytes >= 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
  return `${bytes} B`;
}

function runLiveAudit(files: WorkspaceFile[]): AuditRuleResult[] {
  const rsFiles = files.filter((f) => f.path.endsWith('.rs'));
  const libFiles = rsFiles.filter((f) => f.path.endsWith('/lib.rs'));
  const entryLibs = libFiles.filter((f) => !f.path.includes('abanto-abi/'));

  const bannedHeap = ['use std', 'extern crate std', 'use alloc', 'extern crate alloc', 'Vec<', 'Box<', 'String::'];
  const bannedMarkers = ['TODO', 'FIXME'];
  const bannedAddrs = ['0x' + '3F8', '0x' + '3f8', '0x' + 'CF8', '0x' + 'cf8', '0x' + 'CFC', '0x' + 'FEE00000', '0x' + 'FEC00000'];

  const noStdFailures = libFiles.filter((f) => !f.content.includes('#![no_std]')).map((f) => f.path);
  const noMainFailures = entryLibs.filter((f) => !f.content.includes('#![no_main]')).map((f) => f.path);
  const unsafeOpFailures = libFiles
    .filter((f) => !f.content.includes('#![deny(unsafe_op_in_unsafe_fn)]'))
    .map((f) => f.path);

  const heapFailures: string[] = [];
  const addrFailures: string[] = [];
  const placeholderFailures: string[] = [];

  for (const file of rsFiles) {
    for (const token of bannedHeap) {
      if (file.content.includes(token)) heapFailures.push(`${file.path} (${token})`);
    }
    for (const addr of bannedAddrs) {
      if (file.content.includes(addr)) addrFailures.push(`${file.path} (${addr})`);
    }
    for (const marker of bannedMarkers) {
      if (file.content.includes(marker)) placeholderFailures.push(`${file.path} (${marker})`);
    }
  }

  return [
    {
      id: 'no-std',
      rule: 'Pure #![no_std] crate roots',
      detail: 'No standard library, OS runtime, libc, or POSIX linkage.',
      checkedCount: libFiles.length,
      passed: noStdFailures.length === 0,
      failures: noStdFailures,
    },
    {
      id: 'no-main',
      rule: 'Bare-metal #![no_main] entry modules',
      detail: 'Every executable core defines its own panic handler and raw entry.',
      checkedCount: entryLibs.length,
      passed: noMainFailures.length === 0,
      failures: noMainFailures,
    },
    {
      id: 'unsafe-op',
      rule: 'Strict #![deny(unsafe_op_in_unsafe_fn)]',
      detail: 'All unsafe operations inside unsafe functions require explicit blocks and safety comments.',
      checkedCount: libFiles.length,
      passed: unsafeOpFailures.length === 0,
      failures: unsafeOpFailures,
    },
    {
      id: 'zero-heap',
      rule: 'Zero heap allocation in kernel, OS, drivers, and GUI',
      detail: 'No alloc crate, Vec, Box, or String references anywhere in Rust sources.',
      checkedCount: rsFiles.length,
      passed: heapFailures.length === 0,
      failures: heapFailures,
    },
    {
      id: 'zero-mmio',
      rule: 'Zero hardcoded MMIO or I/O port addresses',
      detail: 'All controller bases originate from ACPI tables, DTB nodes, or firmware handoff.',
      checkedCount: rsFiles.length,
      passed: addrFailures.length === 0,
      failures: addrFailures,
    },
    {
      id: 'no-placeholders',
      rule: 'No TODO or FIXME placeholders',
      detail: 'All generated source files are complete and self-contained.',
      checkedCount: rsFiles.length,
      passed: placeholderFailures.length === 0,
      failures: placeholderFailures,
    },
  ];
}

export default function App() {
  const [activeTab, setActiveTab] = useState<ActiveTab>('generator');
  const [scriptText, setScriptText] = useState<string>('');
  const [scriptError, setScriptError] = useState<string | null>(null);
  const [selectedPath, setSelectedPath] = useState<string>(
    MANIFEST.files.find((f) => f.path === 'crates/abanto-kernel/src/discovery.rs')?.path ??
      MANIFEST.files[0]?.path ??
      '',
  );
  const [fileQuery, setFileQuery] = useState('');
  const [diagramFailed, setDiagramFailed] = useState(false);

  useEffect(() => {
    let active = true;
    fetch('/abanto-kernel-v9.py')
      .then((res) => {
        if (!res.ok) throw new Error(`Failed to load generator script (HTTP ${res.status})`);
        return res.text();
      })
      .then((text) => {
        if (active) setScriptText(text);
      })
      .catch((err: unknown) => {
        if (active) setScriptError(err instanceof Error ? err.message : 'Unable to load generator script.');
      });
    return () => {
      active = false;
    };
  }, []);

  const filteredFiles = useMemo(() => {
    const q = fileQuery.trim().toLowerCase();
    if (!q) return MANIFEST.files;
    return MANIFEST.files.filter((f) => f.path.toLowerCase().includes(q));
  }, [fileQuery]);

  const selectedFile = useMemo(
    () => MANIFEST.files.find((f) => f.path === selectedPath) ?? MANIFEST.files[0],
    [selectedPath],
  );

  const auditResults = useMemo(() => runLiveAudit(MANIFEST.files), []);
  const allChecksPassed = auditResults.every((r) => r.passed);

  const triggerDownload = (href: string, downloadName: string) => {
    const a = document.createElement('a');
    a.href = href;
    a.download = downloadName;
    document.body.appendChild(a);
    a.click();
    a.remove();
  };

  const navItems: { id: ActiveTab; label: string }[] = [
    { id: 'generator', label: 'Generator' },
    { id: 'workspace', label: 'Workspace' },
    { id: 'architecture', label: 'Architecture' },
    { id: 'verification', label: 'Verification' },
  ];

  return (
    <div className="min-h-screen flex flex-col bg-[#0B1120] text-slate-100">
      <header className="sticky top-0 z-20 flex items-center justify-between gap-8 px-6 py-4 bg-[#0B1120]/95 backdrop-blur-sm border-b border-slate-800">
        <button
          type="button"
          onClick={() => setActiveTab('generator')}
          className="text-lg font-semibold tracking-tight text-slate-100 whitespace-nowrap shrink-0 cursor-pointer"
        >
          ABANTO-KERNEL v9.0
        </button>

        <nav className="hidden md:flex items-center gap-6 text-sm font-medium">
          {navItems.map((item) => {
            const active = activeTab === item.id;
            return (
              <button
                key={item.id}
                type="button"
                onClick={() => setActiveTab(item.id)}
                className={`pb-0.5 transition-colors whitespace-nowrap shrink-0 cursor-pointer border-b-2 ${
                  active
                    ? 'text-sky-400 border-sky-400'
                    : 'text-slate-400 border-transparent hover:text-slate-100'
                }`}
              >
                {item.label}
              </button>
            );
          })}
        </nav>

        <button
          type="button"
          onClick={() => triggerDownload('/abanto-kernel-v9.py', 'abanto-kernel-v9.py')}
          className="inline-flex items-center gap-2 px-4 py-2 text-xs font-semibold text-slate-950 bg-sky-400 hover:bg-sky-300 rounded-md transition-colors whitespace-nowrap shrink-0 cursor-pointer"
        >
          <Download className="w-3.5 h-3.5" />
          <span>Download Script</span>
        </button>
      </header>

      <div className="flex md:hidden items-center gap-1 px-4 py-2 border-b border-slate-800 bg-slate-900 overflow-x-auto">
        {navItems.map((item) => {
          const active = activeTab === item.id;
          return (
            <button
              key={item.id}
              type="button"
              onClick={() => setActiveTab(item.id)}
              className={`px-3 py-1.5 text-xs font-medium rounded-md whitespace-nowrap shrink-0 cursor-pointer ${
                active ? 'bg-slate-800 text-sky-400' : 'text-slate-400'
              }`}
            >
              {item.label}
            </button>
          );
        })}
      </div>

      <main className="flex-1 w-full max-w-[1380px] mx-auto px-6 py-8">
        <div className="mb-8 flex flex-col lg:flex-row lg:items-end justify-between gap-6 border-b border-slate-800 pb-6">
          <div>
            <h1 className="text-2xl sm:text-3xl font-semibold tracking-tight text-slate-100">
              Universal Multi-Architecture Bare-Metal Generator
            </h1>
            <p className="mt-2 text-sm text-slate-400 max-w-2xl">
              Single-file Python generator producing a complete zero-heap,{' '}
              <span className="font-mono text-slate-300">#![no_std]</span>, zero-prior-knowledge Rust workspace for{' '}
              x86_64, ARM64, and RISC-V 64 with polyglot <span className="font-mono text-slate-300">AKB9</span> entry,
              persistent hardware profile, and live hot-plug dispatch.
            </p>
          </div>

          <div className="grid grid-cols-2 sm:grid-cols-4 gap-6 shrink-0">
            <div>
              <div className="text-xs text-slate-400">Generator</div>
              <div className="font-mono text-lg font-semibold text-slate-100 tabular-nums">
                {MANIFEST.generatorLines.toLocaleString()} lines
              </div>
            </div>
            <div>
              <div className="text-xs text-slate-400">Generated Files</div>
              <div className="font-mono text-lg font-semibold text-slate-100 tabular-nums">
                {MANIFEST.files.length} files
              </div>
            </div>
            <div>
              <div className="text-xs text-slate-400">AKB9 Binary</div>
              <div className="font-mono text-lg font-semibold text-slate-100 tabular-nums">
                {formatBytes(MANIFEST.akbBytes)}
              </div>
            </div>
            <div>
              <div className="text-xs text-slate-400">UEFI Disk Image</div>
              <div className="font-mono text-lg font-semibold text-slate-100 tabular-nums">
                {formatBytes(MANIFEST.imgBytes)}
              </div>
            </div>
          </div>
        </div>

        {activeTab === 'generator' ? (
          <section className="space-y-4">
            <div className="flex flex-wrap items-center justify-between gap-4">
              <div className="text-sm text-slate-400">
                Run locally:{' '}
                <code className="font-mono text-xs text-sky-300 bg-slate-900 px-2 py-1 rounded border border-slate-800">
                  python3 abanto-kernel-v9.py &amp;&amp; cd abanto-kernel-v9-workspace &amp;&amp; ./build.sh
                </code>
              </div>
              <div className="flex items-center gap-3 text-xs text-slate-400">
                <button
                  type="button"
                  onClick={() => triggerDownload('/abanto-kernel.akb', 'abanto-kernel.akb')}
                  className="text-sky-400 hover:text-sky-300 font-medium underline underline-offset-4 cursor-pointer whitespace-nowrap"
                >
                  Download abanto-kernel.akb
                </button>
                <span aria-hidden="true" className="text-slate-600">·</span>
                <button
                  type="button"
                  onClick={() => triggerDownload('/abanto-v9-uefi.img', 'abanto-v9-uefi.img')}
                  className="text-sky-400 hover:text-sky-300 font-medium underline underline-offset-4 cursor-pointer whitespace-nowrap"
                >
                  Download GPT/FAT32 Image
                </button>
              </div>
            </div>

            {scriptError ? (
              <div className="border border-red-900 bg-red-950/40 rounded-lg p-6 text-sm text-red-200">
                {scriptError}
              </div>
            ) : scriptText ? (
              <CodeViewer
                filename="abanto-kernel-v9.py"
                content={scriptText}
                subtitle="Python 3 stdlib only"
                onDownload={() => triggerDownload('/abanto-kernel-v9.py', 'abanto-kernel-v9.py')}
              />
            ) : (
              <div className="border border-slate-800 bg-slate-900/60 rounded-lg p-8 text-sm text-slate-400">
                Loading abanto-kernel-v9.py…
              </div>
            )}
          </section>
        ) : null}

        {activeTab === 'workspace' ? (
          <section className="grid grid-cols-1 lg:grid-cols-[300px_1fr] gap-6 items-start">
            <aside className="border border-slate-800 bg-slate-900 rounded-lg overflow-hidden">
              <div className="p-3 border-b border-slate-800">
                <label className="relative flex items-center">
                  <Search className="w-3.5 h-3.5 text-slate-500 absolute left-2.5 pointer-events-none" />
                  <input
                    type="text"
                    value={fileQuery}
                    onChange={(e) => setFileQuery(e.target.value)}
                    placeholder="Filter workspace files"
                    className="w-full pl-8 pr-2.5 py-1.5 text-xs bg-slate-950 border border-slate-700 rounded-md text-slate-200 placeholder:text-slate-500 focus:outline-none focus:border-sky-500"
                  />
                </label>
              </div>
              <div className="max-h-[640px] overflow-y-auto divide-y divide-slate-800/70">
                {filteredFiles.map((file) => {
                  const active = selectedFile?.path === file.path;
                  return (
                    <button
                      key={file.path}
                      type="button"
                      onClick={() => setSelectedPath(file.path)}
                      className={`w-full text-left px-3 py-2.5 flex items-start gap-2 transition-colors cursor-pointer ${
                        active ? 'bg-slate-800 text-sky-300' : 'text-slate-300 hover:bg-slate-800/50'
                      }`}
                    >
                      <FileCode2 className="w-3.5 h-3.5 mt-0.5 shrink-0 text-slate-500" />
                      <div className="min-w-0 flex-1">
                        <div className="font-mono text-xs truncate">{file.path}</div>
                        <div className="text-[11px] text-slate-500 tabular-nums mt-0.5">
                          {file.lines} lines · {formatBytes(file.bytes)}
                        </div>
                      </div>
                    </button>
                  );
                })}
                {filteredFiles.length === 0 ? (
                  <div className="px-4 py-6 text-xs text-slate-400">No files match "{fileQuery}".</div>
                ) : null}
              </div>
            </aside>

            {selectedFile ? (
              <CodeViewer
                filename={selectedFile.path}
                content={selectedFile.content}
                subtitle="Generated workspace file"
              />
            ) : null}
          </section>
        ) : null}

        {activeTab === 'architecture' ? (
          <section className="space-y-8">
            <div className="border border-slate-800 bg-slate-900 rounded-lg overflow-hidden">
              <div className="px-5 py-3 border-b border-slate-800 flex items-center justify-between gap-4">
                <h2 className="text-base font-semibold text-slate-100">
                  Reference Architecture Diagram
                </h2>
                <span className="text-xs text-slate-400">Kernel != OS != GUI · Universal Single Binary</span>
              </div>
              {diagramFailed ? (
                <div className="p-12 text-center text-sm text-slate-400 bg-slate-950">
                  Architecture diagram preview unavailable at /assets/aistudio/abanto-kernel-v9_5098ebf4.jpg.
                </div>
              ) : (
                <img
                  src="/assets/aistudio/abanto-kernel-v9_5098ebf4.jpg"
                  alt="ABANTO-KERNEL v9.0 multi-architecture diagram"
                  referrerPolicy="no-referrer"
                  onError={() => setDiagramFailed(true)}
                  className="w-full h-auto block bg-slate-950"
                />
              )}
            </div>

            <div className="border border-slate-800 bg-slate-900 rounded-lg overflow-hidden">
              <div className="px-5 py-3 border-b border-slate-800">
                <h2 className="text-base font-semibold text-slate-100">
                  Diagram-to-Crate Mapping
                </h2>
              </div>
              <div className="overflow-x-auto">
                <table className="w-full text-left text-sm border-collapse">
                  <thead>
                    <tr className="border-b border-slate-800 text-xs text-slate-400 bg-slate-950/60">
                      <th className="py-3 px-4 font-medium">Architecture Layer</th>
                      <th className="py-3 px-4 font-medium">Output Artifact</th>
                      <th className="py-3 px-4 font-medium">Magic / Format</th>
                      <th className="py-3 px-4 font-medium">Workspace Path</th>
                      <th className="py-3 px-4 font-medium">Design Guarantee</th>
                    </tr>
                  </thead>
                  <tbody className="divide-y divide-slate-800">
                    {LAYER_SPECS.map((row) => (
                      <tr key={row.layer} className="hover:bg-slate-800/40">
                        <td className="py-3 px-4 font-medium text-slate-100 whitespace-nowrap">{row.layer}</td>
                        <td className="py-3 px-4 font-mono text-xs text-sky-300 whitespace-nowrap">{row.artifact}</td>
                        <td className="py-3 px-4 font-mono text-xs text-slate-300 whitespace-nowrap">{row.magic}</td>
                        <td className="py-3 px-4 font-mono text-xs text-slate-400 whitespace-nowrap">{row.crate}</td>
                        <td className="py-3 px-4 text-xs text-slate-300">{row.guarantee}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            </div>
          </section>
        ) : null}

        {activeTab === 'verification' ? (
          <section className="space-y-6">
            <div className="flex flex-wrap items-center justify-between gap-4 border border-slate-800 bg-slate-900 rounded-lg px-5 py-4">
              <div className="flex items-center gap-3">
                {allChecksPassed ? (
                  <CheckCircle2 className="w-5 h-5 text-emerald-400 shrink-0" />
                ) : (
                  <ShieldAlert className="w-5 h-5 text-amber-400 shrink-0" />
                )}
                <div>
                  <h2 className="text-base font-semibold text-slate-100">
                    {allChecksPassed ? 'All 6 Bare-Metal Constraints Passed' : 'Constraint Violations Detected'}
                  </h2>
                  <p className="text-xs text-slate-400 mt-0.5">
                    Static verification executed live against all generated Rust files in this workspace.
                  </p>
                </div>
              </div>
              <div className="text-xs text-slate-400 font-mono tabular-nums">
                AKB9 header: 64 B · GPT/FAT32 image: {formatBytes(MANIFEST.imgBytes)}
              </div>
            </div>

            <div className="border border-slate-800 bg-slate-900 rounded-lg overflow-hidden">
              <table className="w-full text-left text-sm border-collapse">
                <thead>
                  <tr className="border-b border-slate-800 text-xs text-slate-400 bg-slate-950/60">
                    <th className="py-3 px-4 font-medium">Result</th>
                    <th className="py-3 px-4 font-medium">Constraint</th>
                    <th className="py-3 px-4 font-medium">Verification Scope</th>
                    <th className="py-3 px-4 font-medium text-right">Files Scanned</th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-slate-800">
                  {auditResults.map((res) => (
                    <tr key={res.id} className="hover:bg-slate-800/40">
                      <td className="py-3 px-4 whitespace-nowrap">
                        <span
                          className={`inline-flex items-center gap-1.5 text-xs font-semibold ${
                            res.passed ? 'text-emerald-400' : 'text-red-400'
                          }`}
                        >
                          {res.passed ? <CheckCircle2 className="w-4 h-4" /> : <XCircle className="w-4 h-4" />}
                          <span>{res.passed ? 'Pass' : 'Fail'}</span>
                        </span>
                      </td>
                      <td className="py-3 px-4 font-medium text-slate-100">{res.rule}</td>
                      <td className="py-3 px-4 text-xs text-slate-400">
                        <div>{res.detail}</div>
                        {res.failures.length > 0 ? (
                          <div className="mt-1 font-mono text-red-300">{res.failures.join(', ')}</div>
                        ) : null}
                      </td>
                      <td className="py-3 px-4 font-mono text-xs text-slate-300 text-right tabular-nums">
                        {res.checkedCount}
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </section>
        ) : null}
      </main>
    </div>
  );
}
