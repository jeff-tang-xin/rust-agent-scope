/** Agent infrastructure (Settings › Tools › Agent Infrastructure): skills, memory files,
 *  the shared blackboard and the MCP server catalog (`agent_infra_*`). */
import type {
  BlackboardView,
  InfraSource,
  McpServerEntry,
  MemoryFile,
  SkillEntry,
} from "@/bindings";
import { call, commands } from "@/platform/ipc";

export interface InfraBackend {
  skills(): Promise<SkillEntry[]>;
  deleteSkill(source: InfraSource, name: string): Promise<void>;
  memoryList(): Promise<MemoryFile[]>;
  memoryRead(name: string): Promise<string>;
  memoryWrite(name: string, content: string): Promise<void>;
  memoryDelete(name: string): Promise<void>;
  blackboard(): Promise<BlackboardView>;
  blackboardUpdate(id: number, content: string): Promise<void>;
  blackboardDelete(id: number): Promise<void>;
  mcpServers(): Promise<McpServerEntry[]>;
}

export const tauriInfra: InfraBackend = {
  skills: () => call(commands.agentInfraSkills()),
  deleteSkill: async (source, name) => {
    await call(commands.agentInfraDeleteSkill(source, name));
  },
  memoryList: () => call(commands.agentInfraMemoryList()),
  memoryRead: (name) => call(commands.agentInfraMemoryRead(name)),
  memoryWrite: async (name, content) => {
    await call(commands.agentInfraMemoryWrite(name, content));
  },
  memoryDelete: async (name) => {
    await call(commands.agentInfraMemoryDelete(name));
  },
  blackboard: () => call(commands.agentInfraBlackboard()),
  blackboardUpdate: async (id, content) => {
    await call(commands.agentInfraBlackboardUpdate(id, content));
  },
  blackboardDelete: async (id) => {
    await call(commands.agentInfraBlackboardDelete(id));
  },
  mcpServers: () => call(commands.agentInfraMcpServers()),
};
