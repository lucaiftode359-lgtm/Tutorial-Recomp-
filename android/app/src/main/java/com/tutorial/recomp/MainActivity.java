package com.tutorial.recomp;

import android.app.Activity;
import android.os.Bundle;
import android.util.Log;
import android.view.Choreographer;
import android.view.SurfaceHolder;
import android.view.SurfaceView;
import android.widget.Toast;

import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;

public final class MainActivity extends Activity implements SurfaceHolder.Callback, Choreographer.FrameCallback {
    private static final String TAG = "TutorialRecomp";
    private static final String CONFIG_NAME = "recomp_config.json";

    private SurfaceView view;
    private long handle = 0;
    private boolean running = false;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        view = new SurfaceView(this);
        view.getHolder().addCallback(this);
        setContentView(view);
    }

    @Override
    public void surfaceCreated(SurfaceHolder holder) {
        File config = stageAssets();
        if (config == null) {
            Toast.makeText(this, "Missing " + CONFIG_NAME + " in assets", Toast.LENGTH_LONG).show();
            return;
        }
        handle = NativeBridge.nativeInit(holder.getSurface(), view.getWidth(), view.getHeight(),
                NativeBridge.BACKEND_VULKAN, config.getAbsolutePath());
        if (handle == 0) {
            Toast.makeText(this, "Runtime failed to start; see logcat", Toast.LENGTH_LONG).show();
            return;
        }
        running = true;
        Choreographer.getInstance().postFrameCallback(this);
    }

    @Override
    public void surfaceChanged(SurfaceHolder holder, int format, int width, int height) {
        if (handle != 0) {
            NativeBridge.nativeResize(handle, width, height);
        }
    }

    @Override
    public void surfaceDestroyed(SurfaceHolder holder) {
        running = false;
        destroyRuntime();
    }

    @Override
    public void doFrame(long frameTimeNanos) {
        if (!running || handle == 0) {
            return;
        }
        if (NativeBridge.nativeFrame(handle)) {
            Choreographer.getInstance().postFrameCallback(this);
        } else {
            Log.e(TAG, "runtime stopped after a failed frame");
            running = false;
            destroyRuntime();
        }
    }

    private void destroyRuntime() {
        if (handle != 0) {
            NativeBridge.nativeDestroy(handle);
            handle = 0;
        }
    }

    /** Copies packaged assets (config and optional guest data) into the app's files directory. */
    private File stageAssets() {
        File root = getFilesDir();
        try {
            copyAssetTree("", root);
        } catch (IOException e) {
            Log.e(TAG, "cannot stage assets", e);
            return null;
        }
        File config = new File(root, CONFIG_NAME);
        return config.isFile() ? config : null;
    }

    private void copyAssetTree(String path, File destination) throws IOException {
        String[] children = getAssets().list(path);
        if (children == null) {
            return;
        }
        for (String child : children) {
            String assetPath = path.isEmpty() ? child : path + "/" + child;
            String[] grandchildren = getAssets().list(assetPath);
            if (grandchildren != null && grandchildren.length > 0) {
                File dir = new File(destination, child);
                dir.mkdirs();
                copyAssetTree(assetPath, dir);
            } else if (!child.equals(".gitkeep")) {
                File target = new File(destination, child);
                destination.mkdirs();
                try (InputStream in = getAssets().open(assetPath);
                     OutputStream out = new java.io.FileOutputStream(target)) {
                    byte[] buffer = new byte[1 << 16];
                    int read;
                    while ((read = in.read(buffer)) > 0) {
                        out.write(buffer, 0, read);
                    }
                }
            }
        }
    }
}
