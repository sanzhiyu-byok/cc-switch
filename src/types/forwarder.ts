export interface ForwarderRouteStatus {
  appType: string;
  providerId: string;
  localPort: number;
  localUrl: string;
  upstreamBaseUrl: string;
  connectionOverride: string;
  chain: string;
}

export interface ForwarderStatus {
  running: boolean;
  routeCount: number;
  routes: ForwarderRouteStatus[];
}
