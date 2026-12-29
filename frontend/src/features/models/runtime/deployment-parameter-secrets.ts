import type { ParameterSecrets } from "@/components/parameters/parameters";
import type { ModelDeployment, ModelDeploymentSecret } from "@/gen/dotcore/model/v1/deployment_pb";

/** The secret engine parameters a deployment holds, each read with `readSecret` when asked for. */
export function deploymentParameterSecrets(
  deployment: ModelDeployment,
  readSecret: (secret: ModelDeploymentSecret["secret"]) => Promise<string>,
): ParameterSecrets {
  return {
    readValue: (parameterId) => readSecret({ case: "engineParameterId", value: parameterId }),
    setIds: new Set(
      deployment.setSecrets.flatMap(({ secret }) =>
        secret.case === "engineParameterId" ? [secret.value] : [],
      ),
    ),
  };
}
