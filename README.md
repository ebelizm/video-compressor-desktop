# Video Compressor Desktop

Clone desktop (Rust + egui) dari ngetes.com/video-compressor.
Memakai ffmpeg/ffprobe native sistem. CRF 18–40 (default 28), preset encode
Cepat/Seimbang/Tajam, resolusi Asli/1080p/720p/480p, FPS Asli/30/24, AAC 96k.

Jalankan: `cargo run --release` (butuh ffmpeg terpasang).

v1.2: info codec/bitrate sumber, peringatan bila hasil berisiko lebih besar
dari file asli (sumber sudah efisien seperti HEVC bitrate rendah + CRF
rendah), dan opsi batas ukuran (default nyala) agar hasil tidak membengkak.
v1.2.1: batas ukuran diperbaiki untuk klip pendek (bufsize 1x maxrate,
batas menyesuaikan durasi, target hasil <=94% file asli).
v1.3.0: tombol "Uji 30 detik dulu" — encode potongan 30 detik dari tengah
file dengan pengaturan terpilih, simpan sebagai -sample30.mp4, dan tampilkan
perkiraan ukuran serta waktu encode penuh sebelum encode sungguhan.

Catatan: repo ini hanya berisi source teks; zip rilis biner tidak ikut terunggah.

Checksum rilis terakhir (17 Des 2026):
- `video-compressor-desktop-v1.3.0.zip` — sha256 `6cc35582bd6f2701ca590b24dd6a8fed9552932fcc06d01c25c1266db6eba988`
