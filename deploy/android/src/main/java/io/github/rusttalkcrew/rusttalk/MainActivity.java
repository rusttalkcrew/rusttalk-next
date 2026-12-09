package io.github.rusttalkcrew.rusttalk;

import android.Manifest;
import android.content.ActivityNotFoundException;
import android.content.ClipData;
import android.content.ContentResolver;
import android.content.ContentValues;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.database.Cursor;
import android.graphics.Bitmap;
import android.graphics.ImageDecoder;
import android.media.AudioAttributes;
import android.media.AudioFocusRequest;
import android.media.AudioManager;
import android.os.Build;
import android.net.Uri;
import android.os.Bundle;
import android.os.Environment;
import android.provider.MediaStore;
import android.provider.OpenableColumns;
import android.system.Os;
import android.security.keystore.KeyGenParameterSpec;
import android.security.keystore.KeyProperties;
import android.security.keystore.StrongBoxUnavailableException;
import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.security.GeneralSecurityException;
import java.security.KeyStore;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import javax.crypto.Cipher;
import javax.crypto.KeyGenerator;
import javax.crypto.SecretKey;
import javax.crypto.spec.GCMParameterSpec;
import android.util.Log;
import android.view.KeyEvent;
import android.text.Editable;
import android.text.InputType;
import android.text.Selection;
import android.view.inputmethod.EditorInfo;
import androidx.activity.OnBackPressedCallback;
import androidx.activity.result.ActivityResultLauncher;
import androidx.activity.result.contract.ActivityResultContracts;
import androidx.core.content.FileProvider;
import com.google.androidgamesdk.GameActivity;
import com.google.androidgamesdk.gametextinput.InputConnection;
import com.google.androidgamesdk.gametextinput.Settings;

/**
 * GameActivity, counting what the keyboard does besides editing its text: presses
 * of its Done key, which winit drops, and deletions before the start of its text
 * (a secret field's is empty). The app reads the counts and turns each into Enter
 * or Backspace (crates/client/src/android.rs). Other actions (Next, Search) are
 * not Enter. The counts start at 0 for each focused field, numbered by the app
 * (editorOwner), so a press always goes to the field it was made in. All of these
 * are used on the UI thread only.
 */
public class MainActivity extends GameActivity {
    public static long editorOwner;
    public static int editorActions;
    public static int deletedBefore;

    public static void editorOwner(long owner) {
        editorOwner = owner;
        editorActions = 0;
        deletedBefore = 0;
    }

    private static final int MICROPHONE = 1;
    private static final int CAMERA = 2;
    private static final int NOTIFICATIONS = 3;
    private static final int PHOTO = 4;
    private volatile boolean voiceReady;
    private volatile int permission;
    private boolean communicationMode;
    // A join finishing after onDestroy must not leave other apps in call routing.
    private boolean destroyed;

    private static native boolean initializeVoice(Context context);

    private static KeyStore identityStore() throws Exception {
        KeyStore store = KeyStore.getInstance("AndroidKeyStore");
        store.load(null);
        return store;
    }

    private SecretKey createIdentityKey(String alias) throws GeneralSecurityException {
        KeyGenParameterSpec.Builder spec = new KeyGenParameterSpec.Builder(alias,
                KeyProperties.PURPOSE_ENCRYPT | KeyProperties.PURPOSE_DECRYPT)
                .setKeySize(256).setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setUserAuthenticationRequired(false);
        KeyGenerator generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore");
        if (Build.VERSION.SDK_INT >= 28 && getPackageManager().hasSystemFeature(
                PackageManager.FEATURE_STRONGBOX_KEYSTORE)) {
            try {
                generator.init(spec.setIsStrongBoxBacked(true).build());
                return generator.generateKey();
            } catch (StrongBoxUnavailableException unavailable) {
                spec.setIsStrongBoxBacked(false);
            }
        }
        generator.init(spec.build());
        return generator.generateKey();
    }

    // The provider chooses a fresh 12-byte IV for every encryption. The remaining
    // bytes are ciphertext followed by the 128-bit GCM authentication tag.
    public byte[] cryptIdentity(String alias, boolean encrypt, byte[] input) throws Exception {
        try {
            SecretKey key = (SecretKey) identityStore().getKey(alias, null);
            if (key == null) {
                if (!encrypt) throw new GeneralSecurityException("Missing Android identity key");
                key = createIdentityKey(alias);
            }
            Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding");
            if (!encrypt) {
                if (input.length < 28) throw new GeneralSecurityException("Truncated wrapped identity");
                cipher.init(Cipher.DECRYPT_MODE, key, new GCMParameterSpec(128, input, 0, 12));
                return cipher.doFinal(input, 12, input.length - 12);
            }
            cipher.init(Cipher.ENCRYPT_MODE, key);
            byte[] iv = cipher.getIV();
            if (iv.length != 12) throw new GeneralSecurityException("Unexpected Keystore IV length");
            byte[] blob = Arrays.copyOf(iv, iv.length + cipher.getOutputSize(input.length));
            cipher.doFinal(input, 0, input.length, blob, iv.length);
            return blob;
        } finally {
            if (encrypt) Arrays.fill(input, (byte) 0);
        }
    }

    // FLAG_SECURE while the recovery words show: screenshots, screen recordings and the
    // recents thumbnail get a blank window (crates/client/src/app.rs, secure_screen).
    public void secureWindow(boolean on) {
        int flag = android.view.WindowManager.LayoutParams.FLAG_SECURE;
        runOnUiThread(() -> {
            if (on) getWindow().addFlags(flag);
            else getWindow().clearFlags(flag);
        });
    }

    public void probeIdentityKey(String identityAlias) throws Exception {
        String alias = identityAlias + "/probe";
        deleteIdentityKey(alias);
        try {
            byte[] blob = cryptIdentity(alias, true, new byte[]{42});
            if (!Arrays.equals(cryptIdentity(alias, false, blob), new byte[]{42}))
                throw new GeneralSecurityException("Android Keystore probe failed");
        } finally {
            deleteIdentityKey(alias);
        }
    }

    public void deleteIdentityKey(String alias) throws Exception {
        identityStore().deleteEntry(alias);
    }

    @Override
    protected void onCreate(Bundle state) {
        // Rust's temp_dir() reads TMPDIR, else /data/local/tmp, which apps can't write.
        // Set before super.onCreate starts the app's native thread.
        try {
            Os.setenv("TMPDIR", getCacheDir().getAbsolutePath(), true);
        } catch (Exception error) {
            Log.e("RustTalk", "Setting TMPDIR failed", error);
        }
        super.onCreate(state);
        // A photo left from before the app last stopped may still hold its location.
        forgetPhotos();
        voiceReady = initializeVoice(getApplicationContext());
        if (!voiceReady) Log.e("RustTalk", "WebRTC initialization failed; voice disabled");
        getOnBackPressedDispatcher().addCallback(this, back);
    }

    // 0 while the system prompt is open, 1 to join, -1 for denial, -2 for init failure.
    public int voicePermission(boolean request) {
        if (!voiceReady) return -2;
        if (checkSelfPermission(Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED)
            return 1;
        if (request) {
            permission = 0;
            runOnUiThread(() -> requestPermissions(new String[]{Manifest.permission.RECORD_AUDIO}, MICROPHONE));
        }
        return permission;
    }

    @Override
    public void onRequestPermissionsResult(int code, String[] names, int[] grants) {
        super.onRequestPermissionsResult(code, names, grants);
        if (code == CAMERA)
            cameraGrant = grants.length > 0 && grants[0] == PackageManager.PERMISSION_GRANTED ? 1 : -1;
        if (code == MICROPHONE)
            permission = grants.length > 0 && grants[0] == PackageManager.PERMISSION_GRANTED ? 1 : -1;
        if (code == PHOTO) {
            if (grants.length > 0 && grants[0] == PackageManager.PERMISSION_GRANTED) openCamera();
            else pickDone();
        }
    }

    private volatile int cameraGrant;
    private boolean resumed;
    private CallCamera camera;

    public synchronized int cameraPermission(boolean request) {
        if (checkSelfPermission(Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED)
            return resumed ? 1 : 0;
        if (request) {
            cameraGrant = 0;
            runOnUiThread(() -> requestPermissions(new String[]{Manifest.permission.CAMERA}, CAMERA));
        }
        return cameraGrant == 0 ? 0 : -1;
    }

    public int cameraDevices() {
        livekit.org.webrtc.Camera2Enumerator devices = new livekit.org.webrtc.Camera2Enumerator(this);
        int mask = 0;
        for (String id : devices.getDeviceNames()) {
            if (devices.isFrontFacing(id)) mask |= 1;
            if (devices.isBackFacing(id)) mask |= 2;
        }
        return mask;
    }

    /**
     * Keep a strip along the left edge for the app's own swipe (the channel list
     * drawer on phones) instead of the system Back gesture; an empty rect gives it
     * back. Window pixels. Android honours at most 200 dp of exclusions per edge
     * and drops the rest, so the band is clamped to a centred 200 dp here too (the
     * app already asks for no more); the rest of the edge stays Back.
     */
    public void excludeLeftEdge(int left, int top, int right, int bottom) {
        if (Build.VERSION.SDK_INT < 29) return;
        runOnUiThread(() -> {
            android.view.View view = findViewById(android.R.id.content);
            if (view == null) return;
            java.util.List<android.graphics.Rect> rects = new java.util.ArrayList<>();
            if (right > left && bottom > top) {
                int cap = (int) (200 * getResources().getDisplayMetrics().density);
                int middle = (top + bottom) / 2;
                int half = Math.min(bottom - top, cap) / 2;
                int[] at = new int[2];
                view.getLocationInWindow(at);
                rects.add(new android.graphics.Rect(left - at[0], middle - half - at[1],
                        right - at[0], middle + half - at[1]));
            }
            view.setSystemGestureExclusionRects(rects);
        });
    }

    public boolean startCamera(boolean front, int w, int h, int fps, long generation) {
        CallCamera next = new CallCamera(this, w, h, fps, generation);
        synchronized (this) {
            if (!resumed || !voiceReady || camera != null) return false;
            camera = next;
        }
        return next.start(front);
    }

    public synchronized int cameraState() { return camera == null ? 0 : camera.state(); }
    public boolean selectCamera(boolean front) {
        CallCamera current;
        synchronized (this) { current = resumed ? camera : null; }
        return current != null && current.select(front);
    }
    public boolean cameraTorch(boolean on) {
        CallCamera current;
        synchronized (this) { current = resumed ? camera : null; }
        return current != null && current.torch(on);
    }

    public synchronized boolean cameraEnded() { return camera == null || camera.ended(); }

    public synchronized void stopCamera() {
        // cancel only invalidates and posts cleanup; it never waits for native work.
        if (camera != null) camera.cancel();
        camera = null;
    }

    @Override protected void onResume() {
        super.onResume();
        synchronized (this) { resumed = true; }
    }

    @Override protected void onPause() {
        synchronized (this) { resumed = false; stopCamera(); }
        super.onPause();
    }

    public synchronized void communicationMode(boolean on) {
        if (communicationMode == on || (on && destroyed)) return;
        AudioManager audio = getSystemService(AudioManager.class);
        // MODE_NORMAL releases this app's mode request and restores system routing.
        audio.setMode(on ? AudioManager.MODE_IN_COMMUNICATION : AudioManager.MODE_NORMAL);
        if (on) {
            if (audio.requestAudioFocus(focus) != AudioManager.AUDIOFOCUS_REQUEST_GRANTED)
                Log.w("RustTalk", "Call audio focus denied");
        } else {
            audio.abandonAudioFocusRequest(focus);
        }
        Intent service = new Intent(this, CallService.class);
        if (on) {
            // Without the permission (Android 13+) the service still runs; only its
            // notification is hidden. The system stops asking after two denials.
            if (Build.VERSION.SDK_INT >= 33 && checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS)
                    != PackageManager.PERMISSION_GRANTED)
                runOnUiThread(() -> requestPermissions(
                        new String[]{Manifest.permission.POST_NOTIFICATIONS}, NOTIFICATIONS));
            // A plain start: joining happens on screen, and the service then moves
            // itself to the foreground (a startForegroundService that fails there
            // would crash the app).
            try {
                startService(service);
            } catch (IllegalStateException | SecurityException error) {
                Log.w("RustTalk", "Call service not started", error);
            }
        } else {
            stopService(service);
        }
        communicationMode = on;
    }

    private final AudioFocusRequest focus = new AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
            .setAudioAttributes(new AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_VOICE_COMMUNICATION)
                    .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH)
                    .build())
            .build();

    @Override
    protected void onDestroy() {
        synchronized (this) {
            destroyed = true;
            communicationMode(false);
        }
        super.onDestroy();
    }

    // Copies a decrypted file the app wrote to its cache into Downloads; the app deletes
    // its copy after. Android 10+ puts it in the shared Downloads collection, which needs
    // no storage permission. Older versions get the app's own Download folder (also no
    // permission; removed with the app). Returns whether it went to the shared Downloads.
    public boolean saveToDownloads(String path, String name, String type) throws Exception {
        if (Build.VERSION.SDK_INT < 29) {
            File folder = getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS);
            if (folder == null) throw new IOException("No shared storage");
            File target = new File(folder, name);
            for (int i = 1; target.exists(); i++) target = new File(folder, "(" + i + ") " + name);
            try (InputStream in = new FileInputStream(path);
                 OutputStream out = new FileOutputStream(target)) {
                copy(in, out);
            }
            return false;
        }
        ContentResolver resolver = getContentResolver();
        ContentValues values = new ContentValues();
        values.put(MediaStore.MediaColumns.DISPLAY_NAME, name);
        values.put(MediaStore.MediaColumns.MIME_TYPE, type);
        values.put(MediaStore.MediaColumns.IS_PENDING, 1);
        Uri uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values);
        if (uri == null) throw new IOException("Downloads refused the file");
        try (InputStream in = new FileInputStream(path);
             OutputStream out = resolver.openOutputStream(uri)) {
            if (out == null) throw new IOException("Downloads gave no stream");
            copy(in, out);
        } catch (Exception error) {
            resolver.delete(uri, null, null);
            throw error;
        }
        values.clear();
        values.put(MediaStore.MediaColumns.IS_PENDING, 0);
        resolver.update(uri, values, null, null);
        return true;
    }

    private static void copy(InputStream in, OutputStream out) throws IOException {
        byte[] buffer = new byte[64 * 1024];
        for (int read; (read = in.read(buffer)) > 0; ) out.write(buffer, 0, read);
    }

    /**
     * The system picker for uploads (crates/client/src/android.rs, pick). The app's
     * picker thread calls pick, waits for pickDone, then copies each picked file into
     * its cache with copyPicked, off the UI thread. Kinds: 0 any file, 1 pictures,
     * 2 a .zip. Neither needs a storage permission: the picker grants each file.
     */
    private static native void pickDone();

    private final List<Uri> picked = new ArrayList<>();

    private final ActivityResultLauncher<Intent> picker = registerForActivityResult(
            new ActivityResultContracts.StartActivityForResult(), result -> {
                Intent data = result.getData();
                synchronized (picked) {
                    picked.clear();
                    if (result.getResultCode() == RESULT_OK && data != null) {
                        ClipData clip = data.getClipData();
                        if (clip != null) {
                            for (int i = 0; i < clip.getItemCount(); i++) picked.add(clip.getItemAt(i).getUri());
                        } else if (data.getData() != null) {
                            picked.add(data.getData());
                        }
                    }
                }
                pickDone();
            });

    public void pick(int kind, boolean multiple) {
        Intent intent;
        if (kind == 1 && Build.VERSION.SDK_INT >= 33) {
            intent = new Intent(MediaStore.ACTION_PICK_IMAGES).setType("image/*");
            if (multiple) intent.putExtra(MediaStore.EXTRA_PICK_IMAGES_MAX, MediaStore.getPickImagesMaxLimit());
        } else {
            intent = new Intent(Intent.ACTION_OPEN_DOCUMENT).addCategory(Intent.CATEGORY_OPENABLE)
                    .putExtra(Intent.EXTRA_ALLOW_MULTIPLE, multiple);
            if (kind == 1) {
                // HEIC/HEIF become JPEG in copyPicked, where ImageDecoder reads them.
                intent.setType("image/*").putExtra(Intent.EXTRA_MIME_TYPES, Build.VERSION.SDK_INT >= 28
                        ? new String[]{"image/png", "image/jpeg", "image/gif", "image/webp", "image/heic", "image/heif"}
                        : new String[]{"image/png", "image/jpeg", "image/gif", "image/webp"});
            } else if (kind == 2) {
                // Providers name .zip files differently.
                intent.setType("*/*").putExtra(Intent.EXTRA_MIME_TYPES, new String[]{
                        "application/zip", "application/x-zip-compressed", "application/x-zip"});
            } else {
                intent.setType("*/*");
            }
        }
        runOnUiThread(() -> {
            synchronized (picked) { picked.clear(); }
            try {
                picker.launch(intent);
            } catch (ActivityNotFoundException error) {
                Log.e("RustTalk", "No file picker", error);
                pickDone();
            }
        });
    }

    /**
     * Takes a photo with the camera app for an upload (android.rs, take_photo),
     * answered like pick. The camera app writes it through the FileProvider
     * (res/xml/photo_paths.xml) into cache/camera, emptied each time. The manifest
     * declares CAMERA for calls, so the capture intent needs it granted first.
     */
    private File photo;

    private final ActivityResultLauncher<Uri> photoTaker = registerForActivityResult(
            new ActivityResultContracts.TakePicture(), taken -> {
                synchronized (picked) {
                    picked.clear();
                    // Some camera apps report success without writing the file.
                    if (Boolean.TRUE.equals(taken) && photo != null && photo.length() > 0)
                        picked.add(photoUri(photo));
                    else
                        forgetPhotos();
                }
                pickDone();
            });

    public void takePhoto() {
        runOnUiThread(() -> {
            synchronized (picked) { picked.clear(); }
            if (checkSelfPermission(Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED)
                openCamera();
            else
                requestPermissions(new String[]{Manifest.permission.CAMERA}, PHOTO);
        });
    }

    private Uri photoUri(File file) {
        return FileProvider.getUriForFile(this, getPackageName() + ".photos", file);
    }

    /** Deletes the camera's photos: kept only until copied for the app. */
    private void forgetPhotos() {
        File[] photos = new File(getCacheDir(), "camera").listFiles();
        if (photos != null) for (File file : photos) file.delete();
    }

    private void openCamera() {
        try {
            forgetPhotos();
            File folder = new File(getCacheDir(), "camera");
            if (!folder.isDirectory() && !folder.mkdirs()) throw new IOException("No camera folder");
            photo = new File(folder, "photo.jpg");
            photoTaker.launch(photoUri(photo));
        } catch (IOException | IllegalArgumentException | ActivityNotFoundException | SecurityException error) {
            // SecurityException: the camera permission was taken back meanwhile.
            Log.e("RustTalk", "No camera app", error);
            forgetPhotos();
            pickDone();
        }
    }

    public int pickedCount() {
        synchronized (picked) { return picked.size(); }
    }

    // Copies picked file `index` into `folder` under its own name; returns that name.
    // A taken photo is deleted once copied, or once copying it failed.
    public String copyPicked(int index, String folder) throws IOException {
        Uri uri;
        synchronized (picked) { uri = picked.get(index); }
        try {
            return copyPicked(uri, folder);
        } finally {
            if (photo != null && uri.equals(photoUri(photo))) forgetPhotos();
        }
    }

    private String copyPicked(Uri uri, String folder) throws IOException {
        ContentResolver resolver = getContentResolver();
        String name = null;
        try (Cursor cursor = resolver.query(uri, new String[]{OpenableColumns.DISPLAY_NAME}, null, null, null)) {
            if (cursor != null && cursor.moveToFirst()) name = cursor.getString(0);
        }
        if (name != null) name = name.replace('/', '_').replace('\\', '_').replace('\0', '_');
        if (name == null || name.isEmpty() || name.equals(".") || name.equals("..")) name = "file";
        if (Build.VERSION.SDK_INT >= 28 && heif(resolver.getType(uri), name)) {
            String jpeg = name.replaceFirst("(?i)\\.(heic|heif)$", "") + ".jpg";
            try {
                toJpeg(uri, new File(folder, jpeg));
                return jpeg;
            } catch (IOException | RuntimeException | OutOfMemoryError error) {
                // The app then says it can't use this kind of picture.
                Log.w("RustTalk", "Converting a HEIC picture failed", error);
                new File(folder, jpeg).delete();
            }
        }
        try (InputStream in = resolver.openInputStream(uri);
             OutputStream out = new FileOutputStream(new File(folder, name))) {
            if (in == null) throw new IOException("The picker gave no stream");
            copy(in, out);
        }
        return name;
    }

    private static boolean heif(String type, String name) {
        if (type != null && type.startsWith("image/hei")) return true;
        String lower = name.toLowerCase(java.util.Locale.ROOT);
        return lower.endsWith(".heic") || lower.endsWith(".heif");
    }

    /** Pixels a converted picture may have (96 MB decoded); larger ones are halved until they fit. */
    private static final long MAX_PIXELS = 24_000_000L;

    /**
     * The app reads only PNG, JPEG, GIF and WebP, so a HEIC/HEIF photo is saved as
     * JPEG, like iOS hands it over. ImageDecoder applies its EXIF orientation.
     */
    private void toJpeg(Uri uri, File out) throws IOException {
        ImageDecoder.Source source = ImageDecoder.createSource(getContentResolver(), uri);
        Bitmap bitmap = ImageDecoder.decodeBitmap(source, (decoder, info, src) -> {
            decoder.setAllocator(ImageDecoder.ALLOCATOR_SOFTWARE);
            long pixels = (long) info.getSize().getWidth() * info.getSize().getHeight();
            int sample = 1;
            while (pixels / ((long) sample * sample) > MAX_PIXELS) sample *= 2;
            decoder.setTargetSampleSize(sample);
        });
        try (OutputStream stream = new FileOutputStream(out)) {
            if (!bitmap.compress(Bitmap.CompressFormat.JPEG, 90, stream)) {
                throw new IOException("JPEG encoding failed");
            }
        } finally {
            bitmap.recycle();
        }
    }

    // A tap on the call notification (CallService) brings this activity back.
    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        CallService.opened(intent);
    }

    @Override
    public void onEditorAction(int action) {
        if (action == EditorInfo.IME_ACTION_DONE) {
            editorActions++;
        }
        super.onEditorAction(action);
    }

    /**
     * GameActivity's keyboard connection, counting what Backspace would delete before
     * the start of the keyboard's text: there the field has text the keyboard doesn't
     * (all of it for a secret field). The view's connection is swapped for this one
     * before anything uses it; GameActivity offers no other way in.
     */
    @Override
    protected InputEnabledSurfaceView createSurfaceView() {
        InputEnabledSurfaceView view = super.createSurfaceView();
        try {
            // Found first: the new connection takes the view's keys as it is made.
            java.lang.reflect.Field field = InputEnabledSurfaceView.class.getDeclaredField("mInputConnection");
            field.setAccessible(true);
            EditorInfo info = view.getEditorInfo();
            // As GameActivity sets it up.
            InputConnection connection = new DeletingConnection(view,
                    new Settings(info, info.inputType == InputType.TYPE_NULL)).setListener(this);
            field.set(view, connection);
        } catch (ReflectiveOperationException | RuntimeException error) {
            Log.e("RustTalk", "Backspace stays within the keyboard's text", error);
        }
        return view;
    }

    private static final int MAX_DELETE = 1 << 16;

    private final class DeletingConnection extends InputConnection {
        /** A Backspace press counted here, whose release is ours too. */
        private boolean deleting;

        DeletingConnection(android.view.View view, Settings settings) {
            super(MainActivity.this, view, settings);
        }

        // Backspace at the buffer's start isn't deleted by GameTextInput: it would
        // go to the app as a key, and start the buffer over each time.
        @Override
        public boolean onKey(android.view.View view, int code, KeyEvent event) {
            if (code == KeyEvent.KEYCODE_DEL && getSoftKeyboardActive()) {
                if (event.getAction() == KeyEvent.ACTION_UP && deleting) {
                    deleting = false;
                    return true;
                }
                Editable text = getEditable();
                int start = Selection.getSelectionStart(text);
                int end = Selection.getSelectionEnd(text);
                boolean atStart = text.length() == 0 || (start == 0 && end == 0);
                if (event.getAction() == KeyEvent.ACTION_DOWN && event.hasNoModifiers() && atStart) {
                    deletedBefore += 1;
                    deleting = true;
                    return true;
                }
            }
            return super.onKey(view, code, event);
        }

        // Backspace (KEYCODE_DEL) also comes here.
        @Override
        public boolean deleteSurroundingTextInCodePoints(int before, int after) {
            count(before, true);
            return super.deleteSurroundingTextInCodePoints(before, after);
        }

        @Override
        public boolean deleteSurroundingText(int before, int after) {
            count(before, false);
            return super.deleteSurroundingText(before, after);
        }

        private void count(int before, boolean codePoints) {
            Editable text = getEditable();
            int start = Math.min(Selection.getSelectionStart(text), Selection.getSelectionEnd(text));
            if (start < 0) return;
            int there = codePoints ? Character.codePointCount(text, 0, start) : start;
            // The app deletes no more than the field has before its cursor.
            if (before > there) deletedBefore += Math.min(before - there, MAX_DELETE);
        }
    }

    /**
     * Back goes to the app (crates/client/src/back.rs) while it has something to
     * close, which it says through backEnabled. At its root the callback is off and
     * Android handles Back: with predictive back (Android 13+, the manifest's
     * enableOnBackInvokedCallback) it shows the home screen behind the app.
     */
    private static native void backPressed();

    private final OnBackPressedCallback back = new OnBackPressedCallback(false) {
        @Override
        public void handleOnBackPressed() {
            backPressed();
        }
    };

    public void backEnabled(boolean on) {
        runOnUiThread(() -> back.setEnabled(on));
    }

    public void toBackground() {
        runOnUiThread(() -> moveTaskToBack(true));
    }

    // Without predictive back, GameActivity hands the Back key to native code and
    // never reaches onBackPressed. Send it to the app instead, on release like
    // Activity, so the app decides (and moves itself to the background at its root).
    @Override
    public boolean onKeyDown(int code, KeyEvent event) {
        if (code != KeyEvent.KEYCODE_BACK) return super.onKeyDown(code, event);
        event.startTracking();
        return true;
    }

    @Override
    public boolean onKeyUp(int code, KeyEvent event) {
        if (code != KeyEvent.KEYCODE_BACK) return super.onKeyUp(code, event);
        if (event.isTracking() && !event.isCanceled()) backPressed();
        return true;
    }
}
