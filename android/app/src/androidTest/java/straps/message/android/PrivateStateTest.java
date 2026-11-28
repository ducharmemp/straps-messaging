package straps.message.android;

import android.app.Instrumentation;
import android.os.Bundle;
import static junit.framework.Assert.*;
import java.io.File;
import java.nio.charset.StandardCharsets;
import java.util.Arrays;

public class PrivateStateTest extends Instrumentation {
    @Override public void onCreate(Bundle arguments) { super.onCreate(arguments); start(); }
    @Override public void onStart() {
        Bundle result = new Bundle();
        try {
            testWrappingAndReload();
            result.putString("result", "private state checks passed");
            finish(android.app.Activity.RESULT_OK, result);
        } catch (Throwable failure) {
            result.putString("failure", failure.toString());
            finish(android.app.Activity.RESULT_CANCELED, result);
        }
    }
    private void testWrappingAndReload() throws Exception {
        File target = new File(getTargetContext().getNoBackupFilesDir(), "endpoint.bin");
        assertFalse("Run only on a fresh disposable emulator", target.exists());
        WrappedState storage = new WrappedState(getTargetContext());
        byte[] secret = "private endpoint state".getBytes(StandardCharsets.UTF_8);
        try {
            storage.save(secret);
            assertTrue(storage.exists());
            assertTrue(Arrays.equals(secret, new WrappedState(getTargetContext()).load()));
            byte[] disk = java.nio.file.Files.readAllBytes(target.toPath());
            assertFalse(new String(disk, StandardCharsets.ISO_8859_1).contains("private endpoint state"));
            disk[disk.length - 1] ^= 1;
            java.nio.file.Files.write(target.toPath(), disk);
            try {
                storage.load();
                fail("Tampered wrapped state accepted");
            } catch (Exception expected) {
                assertTrue(expected instanceof javax.crypto.AEADBadTagException);
            }
        } finally {
            target.delete();
        }
    }
}
