import { lazy, Suspense } from "react";
import { Loader2 } from "lucide-react";
import { useUsageTableColumns } from "@/hooks/useUsageTableColumns";
import { useUsageDateRange } from "@/hooks/useUsageDateRange";

const UsageDashboard = lazy(() =>
  import("./UsageDashboard").then(({ UsageDashboard }) => ({
    default: UsageDashboard,
  })),
);

export function UsagePage() {
  const columns = useUsageTableColumns();
  const dateRange = useUsageDateRange();

  const loading = (
    <div className="flex flex-1 items-center justify-center">
      <Loader2 className="h-8 w-8 animate-spin text-muted-foreground" />
    </div>
  );

  if (columns.isLoading || dateRange.isLoading) return loading;

  return (
    <Suspense fallback={loading}>
      <div className="px-4 pb-6 pt-4 sm:px-6">
        <UsageDashboard
          savedRange={dateRange.range}
          onRangeChange={dateRange.change}
          tableColumns={columns.data}
          onTableColumnsChange={columns.change}
          columnsSaving={columns.saving}
        />
      </div>
    </Suspense>
  );
}
