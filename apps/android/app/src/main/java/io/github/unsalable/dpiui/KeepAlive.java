package io.github.unsalable.dpiui;

import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.net.VpnService;
import android.os.IBinder;

/**
 * Android sureci bellek icin oldururse korumayi geri getirir. VPN hizmetinin START_STICKY'si buna
 * yetmiyor: surec olunce once VPN arayuzu kapaniyor, sistem hizmetten baglantisini koparirken onu
 * olen surecten ayiriyor ve yeniden baslatilacaklar arasina almiyor (Android 16'da olculdu).
 * Bildirim de ekranda kaliyor; koruma acik gorunurken kapali oluyordu. Bu hizmete sistem
 * baglanmadigi icin normal yoldan yeniden baslar. Kendi isi yoktur; VPN ile acilir ve kapanir.
 */
public class KeepAlive extends Service {
    static void start(Context context) {
        context.startService(new Intent(context, KeepAlive.class));
    }

    static void stop(Context context) {
        context.stopService(new Intent(context, KeepAlive.class));
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        // Intent yalnizca sistem yeniden baslattiginda yok.
        if (intent == null) {
            if (VpnService.prepare(this) != null) {
                stopSelf();
                return START_NOT_STICKY;
            }
            startForegroundService(new Intent(this, DpiVpnService.class).setAction(DpiVpnService.ACTION_RESTORE));
        }
        return START_STICKY;
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }
}
