import { type Client, createClient, type Transport } from "@connectrpc/connect";

import { createConsoleTransport } from "@/api/console-transport";
import { consoleManagementOrigin } from "@/api/management-origin";
import { SchedulingRuleService } from "@/gen/dotcore/scheduling/v1/rules_pb";

type SchedulingRuleServiceClient = Pick<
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

/** Creates the scheduling rule client against the management origin the console was served with. */
export function createSchedulingClient(
  endpoint: string | Transport = consoleManagementOrigin(),
): SchedulingClient {
  const transport = createConsoleTransport(endpoint);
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
