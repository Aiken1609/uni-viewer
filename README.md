<p align="center">
  <img src="icon.png" alt="Universal Viewer" width="256">
</p>

<h1 align="center">Universal Viewer</h1>

<p align="center">
  Lihat isi map, shulker box, dan bundle tanpa membukanya, untuk Horizon (Minecraft Java 26.4.1 versi Rust).<br>
  Sepenuhnya di sisi client, jadi jalan di server mana pun, termasuk server vanilla.
</p>

## Preview

<table>
  <tr>
    <td width="50%"><img src="screenshots/1.png" alt="Gambar map di slot dan tooltip"><br><sub>Gambar map di slot chest dan tooltip map, lengkap dengan ID, skala, dan status lock.</sub></td>
    <td width="50%"><img src="screenshots/5.png" alt="Tooltip map di menu server"><br><sub>Tooltip map di menu server; baris dari server, seperti harga, tetap tampil.</sub></td>
  </tr>
  <tr>
    <td width="50%"><img src="screenshots/2.png" alt="Isi bundle dengan Shift"><br><sub>Tahan Shift untuk melihat isi shulker box atau bundle sebagai grid.</sub></td>
    <td width="50%"><img src="screenshots/6.png" alt="Daftar isi dengan Alt"><br><sub>Tahan Alt untuk melihat isinya sebagai daftar, dari item yang paling banyak.</sub></td>
  </tr>
  <tr>
    <td width="50%"><img src="screenshots/3.png" alt="Ingatan ender chest"><br><sub>Isi ender chest terakhir kali dibuka, dilihat dari item ender chest.</sub></td>
    <td width="50%"><img src="screenshots/4.png" alt="Kotak cari"><br><sub>Kotak cari: slot yang cocok diberi garis, sisanya digelapkan.</sub></td>
  </tr>
</table>

## Fitur

- **Gambar map di slot**: map yang sudah termuat menampilkan gambarnya sendiri sebagai ikon, penuh tanpa bingkai,
  di inventory, chest, ender chest, dan hotbar. Bisa dimatikan (**Map pictures on slots: Off**); saat mati, map di
  slot sama sekali tidak diproses dan gambar map hanya dibaca saat map di-hover.
- **Tooltip map**: hover map untuk melihatnya lebih besar di tooltip vanilla, di dalam bingkai map asli game, lengkap
  dengan **ID**, **skala** (1:1 sampai 1:16), dan status **Locked/Unlocked**. Ukuran gambarnya bisa dipilih 64, 96,
  atau 128 px (bawaan), atau **Off** untuk tanpa gambar, di Options > Mods > Universal Viewer.
- **Isi shulker box dan bundle**: tahan **Shift** sambil hover untuk melihat seluruh isinya dalam grid bergaya
  inventory vanilla, berwarna sesuai warna shulker atau bundle-nya (16 warna dye plus versi polos).
- **Daftar isi (Alt)**: tahan **Alt** sambil hover shulker box atau bundle untuk melihat isinya sebagai daftar:
  satu baris per jenis item dengan ikon dan jumlah totalnya, dari yang paling banyak, ditambah total item dan slot
  yang terpakai.
- **Tanda di slot**: shulker box menampilkan bar seberapa penuh isinya di bawah ikonnya, dan shulker box maupun
  bundle menampilkan ikon kecil item yang paling banyak di dalamnya di pojok kiri atas. Bisa diatur (keduanya, bar
  saja, ikon saja, atau mati) di Options > Mods > Universal Viewer.
- **Ingatan ender chest**: setiap kali ender chest dibuka, isinya diingat. Setelah itu, hover item ender chest sambil
  tahan **Shift** (grid) atau **Alt** (daftar) untuk melihat isinya terakhir kali dibuka, per server atau per world.
  Ingatan hanya disimpan selama game berjalan, tidak ditulis ke disk. Bisa dimatikan (**Ender chest memory: Off**):
  isi ender chest tidak dibaca dan tidak disimpan sama sekali.
- **Kotak cari**: di atas layar inventory dan container ada kotak **Search items...**. Ketik nama item, maka slot yang
  berisi item itu, termasuk shulker box, bundle, dan ender chest yang isinya mengandung item tersebut, diberi garis
  kuning dan slot lainnya digelapkan. Esc melepas kotaknya, menutup layar mengosongkannya. Bisa dimatikan
  (**Search field: Off**) di Options > Mods > Universal Viewer; saat mati, tidak ada pencarian sama sekali.
- **Kunci tampilan isi (Ctrl)**: saat isi shulker atau bundle tampil, tahan **Ctrl** untuk mengunci panelnya di
  tempat. Mouse bisa digerakkan ke atas panel untuk membaca setiap item: nama, enchantment, lore, dan gambar map.
  Lepas Ctrl untuk membuka kunci. Di Options > Mods > Universal Viewer, kunci bisa diganti menjadi mode tekan
  (tekan Ctrl sekali untuk mengunci, sekali lagi untuk membuka).
- **Shulker box yang ditaruh**: saat dibuka, panel inventory-nya (latar dan semua slot) ikut berwarna sesuai warna
  shulker-nya.

## Persyaratan

- Horizon Nightly **0ee5716** (28 Desember 2026) atau yang lebih baru dengan API mod yang sama. Sejak 1.0.0 mod ini
  adalah mod **WebAssembly** (wasm): tanpa mixin, berjalan di sandbox Horizon, dan tidak lagi terikat ke satu build
  Nightly. Horizon memeriksa kecocokannya saat memuat; kalau suatu saat Nightly baru mengubah API-nya, layar Mods
  akan menulis alasannya dan mod perlu dibuild ulang.
- Versi 0.2.x dan sebelumnya adalah mod native yang terikat ke Nightly f1bb66f.

## Pasang

Universal Viewer terdaftar di registry Horizon: cari **Universal Viewer** di daftar mod launcher atau di
[playhorizon.dev/mods](https://playhorizon.dev/mods), lalu pasang.

Atau manual: unduh `universal_viewer-<versi>.hmod` dari halaman
[Releases](https://github.com/Aiken1609/uni-viewer/releases), taruh di folder `horizon-mods/` instance kamu (bukan
`horizon-native-mods/`), lalu nyalakan dengan baris `mod.universal_viewer:true` di `horizon-mods.txt`. Kalau masih
ada versi native 0.2.x di `horizon-native-mods/`, keluarkan dulu karena id-nya sama.

## Cara pakai

| Aksi | Cara |
|---|---|
| Lihat gambar map | Langsung tampil di ikon slot |
| Lihat map lebih besar beserta ID, skala, dan status lock | Hover map |
| Lihat isi shulker box atau bundle | Tahan `Shift` sambil hover |
| Kunci panel isi supaya mouse bisa bergerak di atasnya | Tahan `Ctrl` saat panel isi tampil |
| Lihat detail item di dalam panel yang terkunci | Arahkan mouse ke slotnya (tahan `Shift` untuk isi shulker/bundle di dalamnya) |
| Buka kunci panel | Lepas `Ctrl` (mode tekan: tekan `Ctrl` lagi), atau tutup layarnya |
| Shulker box berwarna saat dibuka | Klik kanan shulker box yang ditaruh |

Tanpa `Shift`, shulker box dan bundle menampilkan petunjuk merah "Hold Shift to view contents". Klik di atas panel
yang terkunci tidak mengambil item di slot di bawahnya. Pengaturannya ada di Options > Mods > Universal Viewer:
**Lock key** (tahan atau tekan), **Tooltip map size** (64, 96, 128 px, atau Off), dan **Shulker and bundle slot marks**
(bar isi dan item terbanyak, bar saja, item saja, atau mati), **Map pictures on slots**, **Ender chest memory**, dan
**Search field** (masing-masing On atau Off). Setting yang Off benar-benar berhenti bekerja, bukan hanya
disembunyikan.

Ketiga tombolnya bisa diganti di Options > Controls, di bawah nama mod ini: **Show contents (grid)** (bawaan Shift),
**Show contents (list)** (bawaan Alt), dan **Lock contents preview** (bawaan Ctrl). Untuk Shift, Ctrl, dan Alt, sisi
kiri maupun kanan sama-sama berlaku. Hint di tooltip ikut menampilkan tombol yang dipilih.

## Batasan

- Gambar map berasal dari data yang dikirim server ke client, yaitu untuk map yang pernah ada di inventory, di tangan,
  atau di item frame dekat kamu. Ini juga berlaku untuk map di dalam shulker: map yang belum pernah kamu pegang
  belum punya gambar di client, dan tooltip-nya menulis "Picture not loaded". Map yang belum pernah dikirim tetap memakai ikon dan tooltip vanilla sampai datanya
  diterima. Di singleplayer, dan di server yang juga memasang mod ini, map di chest langsung tampil.
- Maksimal 256 gambar map disimpan sekaligus, masing-masing sebagai texture sendiri. Map yang paling lama tidak
  terlihat dibuang saat ada map baru, dan semuanya dibuang saat keluar dari server atau world.
- Isi menu dibaca bertahap (beberapa slot per tick) dan hanya saat server mengubah isinya, supaya ender chest penuh
  shulker berisi bundle tidak membuat game tersendat. Hasil pencarian di ender chest besar bisa muncul bertahap dalam
  kurang dari sedetik.
- Posisi map di slot dibaca beberapa kali per detik, bukan setiap frame, supaya ringan walau ada banyak shulker
  penuh di layar. Setelah map dipindah, gambarnya bisa terlambat sepersekian detik mengikuti slot barunya.
- Di layar **Creative**, game tidak memberi posisi slot ke mod, jadi mod menghitungnya sendiri dari tata letak
  vanilla: map tampil di baris hotbar di semua tab, dan di seluruh inventory di tab inventory. Map di grid item tab
  lain tetap memakai ikon vanilla.
- Tooltip item di dalam panel terkunci dibuat oleh mod (nama, enchantment, lore, ID map), jadi baris tambahan dari
  mod lain atau server untuk item itu tidak ikut tampil.
- Warna layar shulker yang ditaruh mengikuti tata letak layar vanilla (176 x 166). Resource pack yang memindahkan
  slotnya bisa membuat latarnya tidak pas (slotnya tetap mengikuti posisi aslinya). Warna diambil dari shulker yang
  sedang kamu tatap, jadi shulker yang dibuka lewat command atau plugin tetap tampil vanilla.

## Untuk pengembang

```
horizon-mod.toml           manifest (mod wasm, api = "0.2", side = "client")
Cargo.toml                 horizon-mod-api dan pin SDK ([package.metadata.horizon] sdk)
src/lib.rs                 hook ke game, cache map, dan semua tampilan
assets/universal_viewer/lang/  teks pengaturan (en_us, id_id)
icon.png                   ikon mod (PNG persegi, maks 512 x 512)
```

Build: `cargo horizon-mod build --wasm` (hasilnya `target/horizon-mod/universal_viewer.hmod`). Cek kecocokan dengan
Nightly lain: `cargo horizon-mod fits target/horizon-mod/universal_viewer.hmod --build <commit>`.

Gambar map dibaca dari salinan game sendiri (`map_data`) dan hanya disalin ulang saat `map_revision` berubah. Setiap
gambar map adalah dynamic texture sendiri (`universal_viewer:map/<id>`). Untuk map yang belum pernah dikirim server
ke client (misalnya di dalam chest), mod punya payload opsional untuk meminta gambar map ke server yang juga memasang
mod ini. Server hanya menjawab untuk map yang bisa dilihat pemain itu (di inventory-nya atau di menu yang sedang dia
buka, termasuk di dalam shulker atau bundle di sana), paling banyak 10 jawaban per detik per pemain. Client hanya
menerima jawaban untuk map yang dia minta dan masih ditunggu: maksimal 16 permintaan sekaligus, masing-masing
kedaluwarsa setelah 100 tick.
Manifest-nya memakai `side = "client"`: server Horizon yang tidak memasang mod ini tetap menerima pemain yang
memakainya.

## Lisensi

MIT [LICENSE](https://github.com/Aiken1609/uni-viewer/blob/7c06bc6c90e578d0c980d993a3fe059df4068494/LICENSE). Bingkai map memakai texture `map_background` milik game itu sendiri saat runtime; repo ini tidak menyertakan
aset Minecraft.
