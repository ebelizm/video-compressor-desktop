# Video Compressor Desktop

Clone desktop (Rust + egui) dari ngetes.com/video-compressor.
Memakai ffmpeg/ffprobe native sistem. CRF 18–40 (default 28), preset encode
Cepat/Seimbang/Tajam, resolusi Asli/1080p/720p/480p, FPS Asli/30/24, AAC 96k.

Jalankan: `cargo run --release` (butuh ffmpeg terpasang).

v1.2: info codec/bitrate sumber, peringatan bila hasil berisiko lebih besar
dari file asli (sumber sudah efisien seperti HEVC bitrate rendah + CRF
rendah), dan opsi batas ukuran (default nyala) agar hasil tidak membengkak.

Catatan: repo ini hanya berisi source teks; zip rilis biner tidak ikut terunggah.

Checksum rilis terakhir (16 Des 2026):
- `video-compressor-desktop-v1.2.zip` — sha256 `a10dee5c3474ed62529e7b37f8cd38a28d1789da6caa2a09dee54ee1e9494878`
