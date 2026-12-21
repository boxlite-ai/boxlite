import { AsyncLocalStorage } from "node:async_hooks";

const delegating = new AsyncLocalStorage<boolean>();

export function delegated<T>(call: () => Promise<T>) {
  return delegating.run(true, call);
}

export function usage(key: string) {
  return function <This, Args extends unknown[], Result>(
    method: (this: This, ...args: Args) => Promise<Result>,
  ) {
    return async function (this: This, ...args: Args): Promise<Result> {
      const box = this as {
        _runtime: { _recordUsage?(key: string): void };
        _box?: unknown;
      };
      if (key === "sdk.simplebox.stop" && !box._box)
        return method.apply(this, args);
      if (delegating.getStore()) return method.apply(this, args);
      const result = await delegating.run(true, () => method.apply(this, args));
      if (result !== false) {
        box._runtime._recordUsage?.(key);
      }
      return result;
    };
  };
}
