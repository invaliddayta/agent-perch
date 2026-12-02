package org.agentperch.app;

import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;

/** After a reboot or an app update: start the push service again (a foreground service may be
 * started from BOOT_COMPLETED and MY_PACKAGE_REPLACED). */
public class BootReceiver extends BroadcastReceiver {
    @Override
    public void onReceive(Context c, Intent i) {
        PushService.start(c);
    }
}
