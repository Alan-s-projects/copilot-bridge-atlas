import { useQuery } from "@tanstack/react-query";
import { settingsApi } from "@/lib/api";

export function useAvailableRelease() {
  return useQuery({
    queryKey: ["available-release"],
    enabled: !import.meta.env.VITE_ATLAS_BETA_VERSION,
    queryFn: () => settingsApi.getAvailableReleaseVersion(),
    staleTime: 5 * 60 * 1000,
    retry: false,
  });
}
