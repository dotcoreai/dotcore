import { type Client, createClient } from "@connectrpc/connect";

import { createConsoleTransport } from "@/api/console-transport";
import { resolveManagementOrigin } from "@/api/management-origin";
import { SchedulingRuleService } from "@/gen/dotcore/scheduling/v1/rules_pb";

export type SchedulingRuleServiceClient = Pick<
  Client<typeof SchedulingRuleService>,
  | "listSchedulingRules"
  | "getSchedulingRule"
  | "createSchedulingRule"
  | "replaceSchedulingRule"
  | "deleteSchedulingRule"
>;

export interface SchedulingClient {
  rule: SchedulingRuleServiceClient;
}

const schedulingServerUrl = resolveManagementOrigin(
  import.meta.env.VITE_DOTCORE_MANAGEMENT_ORIGIN,
  {
    allowTestFallback: import.meta.env.MODE === "test",
    allowViteFallback: import.meta.env.DEV || import.meta.env.MODE === "test",
  },
);

/** Creates the scheduling rule client against the management origin the console was served with. */
export function createSchedulingClient(baseUrl = schedulingServerUrl): SchedulingClient {
  const transport = createConsoleTransport(baseUrl);
  const rule = createClient(SchedulingRuleService, transport);

  return {
    rule: {
      listSchedulingRules: rule.listSchedulingRules,
      getSchedulingRule: rule.getSchedulingRule,
      createSchedulingRule: rule.createSchedulingRule,
      replaceSchedulingRule: rule.replaceSchedulingRule,
      deleteSchedulingRule: rule.deleteSchedulingRule,
    },
  };
}
