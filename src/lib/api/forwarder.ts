import { invoke } from "@tauri-apps/api/core";
import type { ForwarderStatus } from "@/types/forwarder";

export const forwarderApi = {
  async getForwarderStatus(): Promise<ForwarderStatus> {
    return invoke("get_forwarder_status");
  },

  async refreshForwarderRoutes(): Promise<ForwarderStatus> {
    return invoke("refresh_forwarder_routes");
  },
};
