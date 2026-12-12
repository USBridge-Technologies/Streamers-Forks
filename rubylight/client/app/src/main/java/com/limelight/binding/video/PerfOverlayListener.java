package com.limelight.binding.video;

public interface PerfOverlayListener {
    void onPerfUpdate(String video, String network, String decode, CharSequence statisticsText,
                      CharSequence compactText, CharSequence microText);

    /** Delivers structured telemetry for 4-style and per-metric filtered HUD rendering. */
    default void onPerfSnapshot(PerformanceHudConfig.Snapshot snapshot) {
    }
}
