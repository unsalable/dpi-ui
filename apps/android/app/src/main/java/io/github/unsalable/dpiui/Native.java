package io.github.unsalable.dpiui;

import android.content.Context;

import java.util.Locale;

/** Rust kutuphanesi (libdpiui.so): motor, VPN aktarimi ve arayuz. */
final class Native {
    private static boolean ready;

    private Native() {}

    /**
     * Kutuphaneyi yukler ve bir kez hazirlar (veri klasoru, sistem dili, Java sinifi). Etkinlik,
     * VPN hizmeti, acilis alicisi ve hizli ayar hangisi once calisirsa o cagirir.
     */
    static synchronized void ensureInit(Context context) {
        if (ready) {
            return;
        }
        Context app = context.getApplicationContext();
        Bridge.app = app;
        System.loadLibrary("dpiui");
        init(app.getFilesDir().getAbsolutePath(), Locale.getDefault().getLanguage());
        ready = true;
    }

    private static native void init(String dataDir, String language);

    /** Baglanir; {@code onlyIfAuto}: yalnizca kayitli secimler (otomatik baglan, reklam engelleyici) acilir. */
    static native void connect(boolean onlyIfAuto);

    /** Surec oldurulup geri geldi: son hal surer. */
    static native void restore();

    /** Engellenen site uygulama kapanana kadar acilabilsin. */
    static native void allowHost(String host);

    /** Yalnizca engel asmayi kapatir (hizli ayar). */
    static native void disconnect();

    /** Engel asmayi ve reklam engelleyiciyi kapatir (bildirim). */
    static native void stopAll();

    static native boolean isConnected();

    /** "Korumali" / "Kapali", uygulamanin secili dilinde. */
    static native String statusLabel(boolean on);

    static native void onVpnPermission(boolean granted);

    /** VPN arayuzu kuruldu; tanitici artik Rust'in ({@code detachFd}). */
    static native void onTunReady(int fd);

    static native void onTunFailed(String message);

    static native void onVpnRevoked();

    /** Paket yukleyicisi kurmadi (kullanici vazgecti ya da hata). */
    static native void onInstallResult(boolean ok, String message);
}
