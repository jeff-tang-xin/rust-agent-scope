/**
 * Settings › Tools › Agent Infrastructure: the management view for what the built-in
 * agent draws on (skills, MCP servers) and accumulates (memory files, blackboard).
 */
import { lazyComponent } from "@/ui";
import { registerSettingsPage } from "@/workbench/contributions";

export const INFRA_PAGE = "tools.agentInfra";

/** Settings › Tools › Agent Infrastructure (also used by the Settings window). */
export function activateSettingsPages(): () => void {
  return registerSettingsPage({
    id: INFRA_PAGE,
    title: "Agent Infrastructure",
    group: "Tools",
    order: 501,
    keywords: ["skills", "memory", "blackboard", "mcp", "agent", "notes", "infrastructure"],
    component: lazyComponent(() => import("./InfraPage").then((m) => m.InfraPage)),
  });
}

export function activate(): () => void {
  return activateSettingsPages();
}
