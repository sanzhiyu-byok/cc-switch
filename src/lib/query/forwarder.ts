import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { forwarderApi } from "@/lib/api/forwarder";

export function useForwarderStatus() {
  return useQuery({
    queryKey: ["forwarderStatus"],
    queryFn: () => forwarderApi.getForwarderStatus(),
    refetchInterval: 4000,
    placeholderData: (previousData) => previousData,
  });
}

export function useRefreshForwarderRoutes() {
  const queryClient = useQueryClient();

  return useMutation({
    mutationFn: () => forwarderApi.refreshForwarderRoutes(),
    onSuccess: (status) => {
      queryClient.setQueryData(["forwarderStatus"], status);
    },
  });
}
