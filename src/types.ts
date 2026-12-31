export interface WorkspaceFile {
  path: string;
  bytes: number;
  lines: number;
  content: string;
}

export interface KernelManifest {
  generatorBytes: number;
  generatorLines: number;
  akbBytes: number;
  imgBytes: number;
  files: WorkspaceFile[];
}

export interface AuditRuleResult {
  id: string;
  rule: string;
  detail: string;
  checkedCount: number;
  passed: boolean;
  failures: string[];
}

export type ActiveTab = 'generator' | 'workspace' | 'architecture' | 'verification';
