import { clone } from "@bufbuild/protobuf";
import { render, screen, within } from "@testing-library/react";
import { createRef } from "react";
import { MemoryRouter } from "react-router-dom";
import { describe, expect, it, vi } from "vitest";

import { syntheticCatalog } from "@/features/models/catalog/catalog-table-test-support";
import { projectModelRows } from "@/features/models/profiles/model-row";
import { type Model, ModelSchema } from "@/gen/dotcore/catalog/v1/model_pb";

import { CatalogModelInspector } from "./catalog-model-inspector";

const { engines, hardwareClasses, models } = syntheticCatalog();
const [, bare] = models;

function renderInspector(model: Model) {
  const [row] = projectModelRows({
    deployments: [],
    engines,
    hardwareClasses,
    estimates: new Map(),
    models: [model],
  });
  render(
    <MemoryRouter>
      <CatalogModelInspector
        memoryPending={false}
        model={model}
        onDeploy={vi.fn()}
        onOpenChange={vi.fn()}
        open
        openerRef={createRef<HTMLElement>()}
        pending={false}
        row={row}
      />
    </MemoryRouter>,
  );
}

describe("Catalog model inspector", () => {
  it("badges a deprecated model in its details", () => {
    const deprecated = clone(ModelSchema, bare);
    deprecated.deprecated = true;
    renderInspector(deprecated);

    const section = screen.getByRole("region", { name: "Catalog model" });
    expect(within(section).getByText("Deprecated")).toBeVisible();
  });

  it("shows no badge for a current model", () => {
    renderInspector(bare);

    expect(screen.queryByText("Deprecated")).not.toBeInTheDocument();
  });
});
