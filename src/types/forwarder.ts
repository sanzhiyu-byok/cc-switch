export type ForwarderTokenStatus = "unknown" | "available" | "partial";

export interface ForwarderTokenUsage {
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheCreationTokens: number;
}

export interface ForwarderRouteStatus {
  appType: string;
  providerId: string;
  localPort: number;
  localUrl: string;
  upstreamBaseUrl: string;
  connectionOverride: string;
  chain: string;
  requestCount: number;
  totalUploadBytes: number;
  totalDownloadBytes: number;
  uploadBps: number;
  downloadBps: number;
  startedAtMs: number;
  lastActiveAtMs: number | null;
  tokenStatus: ForwarderTokenStatus;
  tokenUsage: ForwarderTokenUsage | null;
}

export interface ForwarderStatus {
  running: boolean;
  routeCount: number;
  routes: ForwarderRouteStatus[];
  activeApps: string[];
  totalRequestCount: number;
  totalUploadBytes: number;
  totalDownloadBytes: number;
  uploadBps: number;
  downloadBps: number;
  startedAtMs: number | null;
  tokenStatus: ForwarderTokenStatus;
  tokenUsage: ForwarderTokenUsage | null;
}
