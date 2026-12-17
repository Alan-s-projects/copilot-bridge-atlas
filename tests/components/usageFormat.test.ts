import { describe, expect, it } from "vitest";
import {
  formatOutputTokensPerSecond,
  formatTokensShort,
  getOutputTokensPerSecond,
  formatReadCacheHitRate,
  formatCostBreakdown,
} from "@/components/usage/format";

describe("usage format helpers", () => {
  it.each([
    [35, 680964, 110, "99.9%"],
    [1, 9999, 0, "99.9%"],
    [0, 9999, 1, "99.9%"],
    [71, 29, 0, "29.0%"],
    [1, 2, 0, "66.6%"],
  ] as const)(
    "truncates cache hit labels for %i fresh, %i cached and %i written",
    (freshInputTokens, cacheReadTokens, cacheCreationTokens, expected) => {
      expect(
        formatReadCacheHitRate({
          freshInputTokens,
          cacheReadTokens,
          cacheCreationTokens,
        }),
      ).toBe(expected);
    },
  );

  it("uses server-normalized fresh input and excludes output from read hit rate", () => {
    const log = {
      appType: "codex",
      inputTokens: 1000,
      freshInputTokens: 100,
      cacheReadTokens: 800,
      cacheCreationTokens: 100,
      outputTokens: 9000,
    };
    expect(formatReadCacheHitRate(log)).toBe("80.0%");
    const withoutOutput = { ...log, outputTokens: 0 };
    expect(formatReadCacheHitRate(withoutOutput)).toBe("80.0%");
    expect(
      formatReadCacheHitRate({
        ...log,
        freshInputTokens: 0,
        cacheReadTokens: 0,
        cacheCreationTokens: 0,
      }),
    ).toBe("--");
  });

  it("preserves normalized zero input and counts cache writes as misses", () => {
    expect(
      formatReadCacheHitRate({
        freshInputTokens: 0,
        cacheReadTokens: 800,
        cacheCreationTokens: 200,
      }),
    ).toBe("80.0%");
    expect(
      formatReadCacheHitRate({
        freshInputTokens: 0,
        cacheReadTokens: 800,
        cacheCreationTokens: 0,
      }),
    ).toBe("100.0%");
  });

  it("shows all stored cost components and the multiplier without repricing", () => {
    expect(
      formatCostBreakdown({
        inputCostUsd: "0.003",
        outputCostUsd: "0.0075",
        cacheReadCostUsd: "0.00006",
        cacheCreationCostUsd: "0.000375",
        costMultiplier: "1.5",
      }),
    ).toBe(
      "Fresh input: $0.003000; Cached Input: $0.000060; Output: $0.007500; Cache Write: $0.000375; Cost multiplier: x1.5",
    );
  });

  it("formats compact English token units", () => {
    expect(formatTokensShort(12_345)).toBe("12.3K");
    expect(formatTokensShort(123_456_789, 2)).toBe("123.46M");
    expect(formatTokensShort(2_650_000, 1)).toBe("2.7M");
    expect(formatTokensShort(180_000, 1)).toBe("180.0K");
  });

  it("calculates streaming TPS from generation duration after first token", () => {
    expect(
      getOutputTokensPerSecond({
        outputTokens: 120,
        latencyMs: 10_000,
        firstTokenMs: 4_000,
      }),
    ).toBe(20);
  });

  it("prefers explicit durationMs for output TPS", () => {
    expect(
      getOutputTokensPerSecond({
        outputTokens: 120,
        latencyMs: 10_000,
        firstTokenMs: 4_000,
        durationMs: 3_000,
      }),
    ).toBe(40);
  });

  it("falls back to full latency when first token timing is missing", () => {
    expect(
      getOutputTokensPerSecond({
        outputTokens: 120,
        latencyMs: 10_000,
      }),
    ).toBe(12);
  });

  it("does not show TPS without positive tokens or duration", () => {
    expect(
      formatOutputTokensPerSecond({
        outputTokens: 0,
        latencyMs: 10_000,
      }),
    ).toBeNull();
    expect(
      formatOutputTokensPerSecond({
        outputTokens: 120,
        latencyMs: 4_000,
        firstTokenMs: 4_000,
      }),
    ).toBeNull();
  });

  it("formats TPS with integer or single-decimal precision", () => {
    expect(
      formatOutputTokensPerSecond({
        outputTokens: 121,
        latencyMs: 10_000,
      }),
    ).toBe("12");
    expect(
      formatOutputTokensPerSecond({
        outputTokens: 1,
        latencyMs: 4_000,
      }),
    ).toBe("0.3");
  });
});
