<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/png-tracer-logo-dark.svg">
    <img src="assets/png-tracer-logo-light.svg" alt="png-tracer" width="480">
  </picture>
</p>

# png-tracer

A PNG and APNG decoder and encoder in Rust, with no dependencies and no unsafe code. The DEFLATE and zlib code it needs is
its own too, and can be used separately.

```rust
// Decode to 8-bit RGBA, whatever format the file is in.
let image = png_tracer::decode(&file)?;
let (width, height) = (image.info.width, image.info.height);
let rgba = image.into_rgba8();

// Encode.
let file = png_tracer::encode_rgba8(width, height, &rgba)?;
```

With more control:

```rust
use png_tracer::{ColorType, Decoder, Effort, Encoder, Info, Text};

// A viewer may prefer half an image over none.
let image = Decoder::new(&file).max_bytes(200 << 20).tolerant(true).decode()?;

// Animations: complete pictures, one at a time.
for frame in Decoder::new(&file).frames()?.rendered() {
    let frame = frame?;
    show(&frame.rgba, frame.duration);
}

// The smallest file, with metadata.
let mut info = Info::new(width, height, ColorType::Rgb, 8);
info.metadata.text.push(Text::new("Title", "Moonforge"));
let file = Encoder::new(info).effort(Effort::Best).optimize_format(true).encode(&rgb)?;
```

`cargo doc --open` shows the rest.

## What it does

- Reads and writes all color types and bit depths, interlaced or not.
- Reads and writes animations (APNG), and draws their frames.
- Keeps metadata: color space (cICP, iCCP, sRGB, gAMA, cHRM, mDCV, cLLI), text, Exif, time, pixel density, background,
  and chunks it does not know.
- `optimize_format` stores an image in a more compact format when that gives exactly the same colors, such as a palette or
  gray.

What it does not do:

- It does not convert colors. Pixels come out as stored, and the color space is in the metadata.
- It works on whole files in memory, not on streams.

## Speed and size

19 images of different kinds (photos, screenshots, diagrams, art), 67 MB of pixels, on one x86-64 machine. Expect other
numbers for other images.

| | Total size | Encoding | Decoding |
|---|---:|---:|---:|
| libpng 1.6.43, level 1 | 18.42 MB | 50 MB/s | |
| `Effort::Fast` | 17.09 MB | 86 MB/s | |
| libpng 1.6.43, level 6 | 16.76 MB | 16 MB/s | 177 MB/s |
| `Effort::Balanced`, the default | 16.45 MB | 26 MB/s | 325 MB/s |
| `Effort::Best` with `optimize_format`, 4 threads | 15.78 MB | 1.1 MB/s | |
| oxipng 10.2.1, `-o max`, 4 threads | 15.76 MB | 1.5 MB/s | |

Decoding was measured on the original files. `cargo run --release --example recode -- FILE...` measures your own.

## Tests

`cargo test` runs everything. To include the [PngSuite](https://github.com/image-rs/image-png/tree/master/tests/pngsuite)
images, which are not part of this repository, run `tests/fetch-pngsuite.sh` first. What is expected of them was produced
with libpng.

## Sources

Written from the specifications: PNG Third Edition (W3C), RFC 1950 (zlib) and RFC 1951 (DEFLATE). It contains no code from
other PNG or DEFLATE implementations.

## License

[MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE), whichever you prefer.
