export class ApiError extends Error {
  status: number;
  constructor(status: number, message: string) {
    super(message);
    this.status = status;
  }
}

export async function api<T = unknown>(path: string, body?: object, method: "POST" | "PATCH" = "POST"): Promise<T> {
  const abort = new AbortController();
  const timeout = setTimeout(() => abort.abort(), 15000);
  try {
    const response = await fetch("/api/" + path, {
      signal: abort.signal, cache: "no-store", credentials: "same-origin", redirect: "error",
      ...(body === undefined ? {} : {
        method,
        headers: { "Content-Type": "application/json", "X-Lab-Request": "1" },
        body: JSON.stringify(body)
      })
    });
    const value = response.status === 204 ? null : await response.json();
    if (!response.ok) {
      throw new ApiError(response.status,
        typeof value?.detail === "string" ? value.detail : "请求未完成，请检查输入和服务状态。");
    }
    return value;
  } catch (error) {
    if (error instanceof ApiError) throw error;
    throw new ApiError(0, body ? "无法确认操作结果，请先刷新核对，避免重复提交。" : "无法获取数据，请检查服务连接。");
  } finally {
    clearTimeout(timeout);
  }
}
