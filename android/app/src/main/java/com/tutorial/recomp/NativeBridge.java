package com.tutorial.recomp;

import android.view.Surface;

/** JNI entry points implemented by crates/tutorial-runtime (android module). */
public final class NativeBridge {
    static {
        System.loadLibrary("tutorial_runtime");
    }

    /** Backend codes: 0 = DirectX 12, 1 = Vulkan, 2 = OpenGL. */
    public static final int BACKEND_VULKAN = 1;

    private NativeBridge() {}

    /** Returns a runtime handle, or 0 on failure. */
    public static native long nativeInit(Surface surface, int width, int height, int backend, String configPath);

    public static native void nativeResize(long handle, int width, int height);

    /** Runs one frame. Returns false when the runtime has failed and should be destroyed. */
    public static native boolean nativeFrame(long handle);

    public static native void nativeSetOverlay(long handle, boolean visible);

    public static native void nativeDestroy(long handle);
}
