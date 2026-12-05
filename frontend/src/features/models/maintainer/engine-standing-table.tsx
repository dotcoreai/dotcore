import { InspectorSectionHeader } from "@/components/ui/inspector-section-header";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";

import type { EngineStandingRole, EngineStandingRow } from "./engine-standing";

/**
 * The engines' standing on the Maintainer page: each live engine release with its role in its line
 * and how many catalog profiles run it, by how well the catalog sizes them.
 */
export function EngineStandingTable({ rows }: { rows: readonly EngineStandingRow[] }) {
  return (
    <section aria-labelledby="engine-standing-heading" className="flex min-w-0 flex-col gap-2">
      <InspectorSectionHeader
        headingId="engine-standing-heading"
        meta="Profiles by how well they are sized"
        title="Engine releases"
      />
      <div className="overflow-hidden rounded-xl border border-border bg-card">
        <Table>
          <TableHeader>
            <TableRow className="hover:bg-transparent">
              <TableHead className={headClassName}>Release</TableHead>
              <TableHead className={headClassName}>Role</TableHead>
              <TableHead className={numberHeadClassName}>Models</TableHead>
              <TableHead className={numberHeadClassName}>Sized</TableHead>
              <TableHead className={numberHeadClassName}>Carried over</TableHead>
              <TableHead className={numberHeadClassName}>Not sized</TableHead>
              <TableHead className={numberHeadClassName}>Pinned</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {rows.map((row) => (
              <TableRow
                className="hover:bg-transparent"
                key={`${row.engineLineId}/${row.releaseId}`}
              >
                <TableCell className="px-3 py-2 text-[13px]">
                  <span className="font-mono text-xs">{row.releaseId}</span>
                </TableCell>
                <TableCell className="px-3 py-2 text-[13px]">{roleLabels[row.role]}</TableCell>
                <TableCell className={numberCellClassName}>{row.models}</TableCell>
                <TableCell className={numberCellClassName}>{row.sized}</TableCell>
                <TableCell className={numberCellClassName}>{row.carriedOver}</TableCell>
                <TableCell className={numberCellClassName}>{row.notSized}</TableCell>
                <TableCell className={numberCellClassName}>{row.pinned}</TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      </div>
    </section>
  );
}

const headClassName = "h-auto px-3 py-2 text-xs text-muted-foreground";

const numberHeadClassName = `${headClassName} text-right`;

const numberCellClassName = "px-3 py-2 text-right text-[13px] tabular-nums";

const roleLabels: Record<EngineStandingRole, string> = {
  candidate: "Candidate",
  default: "Default",
  pinned: "Pinned",
};
