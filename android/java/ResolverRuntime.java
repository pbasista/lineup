package org.lineup.tv;

import android.content.Context;
import android.content.res.AssetManager;
import android.system.ErrnoException;
import android.system.Os;

import java.io.BufferedReader;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.io.InputStreamReader;
import java.nio.charset.StandardCharsets;
import java.nio.file.FileVisitResult;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.SimpleFileVisitor;
import java.nio.file.StandardCopyOption;
import java.nio.file.attribute.BasicFileAttributes;
import java.util.UUID;

final class ResolverRuntime {
    private static final String ASSETS = "resolver/";
    private static final String[] RESOURCES = {"stdlib.zip", "extractor.zip", "cert.pem", "openssl.cnf"};

    private ResolverRuntime() {}

    static String[] prepare(Context context) throws IOException {
        File nativeDir = new File(context.getApplicationInfo().nativeLibraryDir);
        File python = executable(nativeDir, "liblr_python.so");
        File qjs = executable(nativeDir, "liblr_qjs.so");
        File root = install(context, nativeDir);
        return new String[] { root.getPath(), python.getPath(), qjs.getPath() };
    }

    private static File executable(File dir, String name) throws IOException {
        File file = new File(dir, name);
        if (!file.isFile() || !file.canExecute()) throw new IOException("Native resolver is not installed");
        return file;
    }

    private static synchronized File install(Context context, File nativeDir) throws IOException {
        AssetManager assets = context.getAssets();
        String version;
        try (BufferedReader input = text(assets, "version")) {
            version = input.readLine();
        }
        if (version == null || !version.matches("[a-f0-9]{64}")) throw new IOException("Invalid resolver version");
        String install = UUID.nameUUIDFromBytes(nativeDir.getPath().getBytes(StandardCharsets.UTF_8)).toString();
        File base = new File(context.getNoBackupFilesDir(), "resolver-runtime");
        File root = new File(base, version.substring(0, 16) + "-" + install);
        if (root.isDirectory()) return root;
        Files.createDirectories(base.toPath());
        Path stage = Files.createTempDirectory(base.toPath(), "stage-");
        try {
            for (String resource : RESOURCES) {
                try (InputStream input = assets.open(ASSETS + resource, AssetManager.ACCESS_STREAMING)) {
                    Path output = stage.resolve(resource);
                    Files.copy(input, output);
                    if (!output.toFile().setReadOnly()) throw new IOException("Could not protect runtime resources");
                }
            }
            Files.createDirectory(stage.resolve("needed"));
            Files.createDirectory(stage.resolve("dynload"));
            try (BufferedReader links = text(assets, "native-links.txt")) {
                String line;
                while ((line = links.readLine()) != null) {
                    String[] fields = line.split(" ", -1);
                    if (fields.length != 2 || !fields[0].matches("(?:needed|dynload)/[A-Za-z0-9_.+-]+\\.so(?:[.0-9]*)")
                            || !fields[1].matches("liblr_[A-Za-z0-9_.+-]+\\.so")) {
                        throw new IOException("Invalid native resolver link");
                    }
                    File library = new File(nativeDir, fields[1]);
                    if (!library.isFile()) throw new IOException("Missing native resolver library");
                    // The inode backing this symlink remains an APK-installed ELF under nativeLibraryDir.
                    Os.symlink(library.getPath(), stage.resolve(fields[0]).toString());
                }
            }
            Files.move(stage, root.toPath(), StandardCopyOption.ATOMIC_MOVE);
        } catch (ErrnoException error) {
            throw new IOException("Could not link native resolver libraries", error);
        } finally {
            deleteTree(stage);
        }
        File[] obsolete = base.listFiles();
        if (obsolete != null) {
            for (File old : obsolete) if (!old.equals(root)) deleteTree(old.toPath());
        }
        return root;
    }

    private static BufferedReader text(AssetManager assets, String name) throws IOException {
        return new BufferedReader(new InputStreamReader(assets.open(ASSETS + name), StandardCharsets.US_ASCII));
    }

    private static void deleteTree(Path path) throws IOException {
        if (!Files.exists(path)) return;
        // Do not follow symlinks to installed libraries during cleanup.
        Files.walkFileTree(path, new SimpleFileVisitor<Path>() {
            @Override public FileVisitResult visitFile(Path file, BasicFileAttributes attributes) throws IOException {
                Files.delete(file);
                return FileVisitResult.CONTINUE;
            }
            @Override public FileVisitResult postVisitDirectory(Path directory, IOException error) throws IOException {
                if (error != null) throw error;
                Files.delete(directory);
                return FileVisitResult.CONTINUE;
            }
        });
    }
}
