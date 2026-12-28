use image::{
    ExtendedColorType,
    codecs::ico::{IcoEncoder, IcoFrame},
};
use std::{env, fs, path::PathBuf, process::Command};

// The two tapered tongues of the dashboard flame, in a 32-unit square.
// Each side of each tongue is a cubic Bézier, joined at the tips.
type Point = (f32, f32);
const FLAME: [[Point; 6]; 2] = [
    [
        (15., 1.),
        (20., 11.),
        (-6., 17.),
        (12., 31.),
        (4., 20.),
        (32., 14.),
    ],
    [
        (25., 9.),
        (27., 17.),
        (12., 20.),
        (17., 31.),
        (18., 25.),
        (36., 22.),
    ],
];

fn raster(size: u32, colors: [[u8; 3]; 2]) -> Vec<u8> {
    let n = size as usize;
    let mut pixels = vec![0u8; n * n * 4];
    for ([a, b, c, d, e, f], color) in FLAME.into_iter().zip(colors) {
        let mut path = Vec::new();
        for [p, q, r, s] in [[a, b, c, d], [d, e, f, a]] {
            for i in 0..=96 {
                let t = i as f32 / 96.;
                let u = 1. - t;
                let cubic = |a: f32, b: f32, c: f32, d: f32| {
                    (a * u * u * u + 3. * b * u * u * t + 3. * c * u * t * t + d * t * t * t)
                        * size as f32
                        / 32.
                };
                path.push((cubic(p.0, q.0, r.0, s.0), cubic(p.1, q.1, r.1, s.1)));
            }
        }
        // Eight subpixel scanlines and exact horizontal coverage at every size.
        for row in 0..n {
            let mut alpha = vec![0f32; n];
            for sub in 0..8 {
                let y = row as f32 + (sub as f32 + 0.5) / 8.;
                let mut cuts = Vec::new();
                for edge in path.windows(2) {
                    let ((x1, y1), (x2, y2)) = (edge[0], edge[1]);
                    if (y1 > y) != (y2 > y) {
                        cuts.push(x1 + (x2 - x1) * (y - y1) / (y2 - y1));
                    }
                }
                cuts.sort_by(f32::total_cmp);
                for &[l, r] in cuts.as_chunks::<2>().0 {
                    for (x, amount) in alpha.iter_mut().enumerate() {
                        *amount += (r.min(x as f32 + 1.) - l.max(x as f32)).max(0.) / 8.;
                    }
                }
            }
            for (x, amount) in alpha.into_iter().enumerate() {
                let idx = (row * n + x) * 4;
                if amount > 0. {
                    pixels[idx..idx + 3].copy_from_slice(&color);
                    pixels[idx + 3] = (amount * 255.).round() as u8;
                }
            }
        }
    }
    pixels
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let orange = [[255, 96, 27], [255, 147, 50]];
    let mut frames = Vec::new();
    for n in [16, 20, 24, 32, 40, 48, 64, 96, 128, 256] {
        let data = raster(n, orange);
        if n == 64 {
            fs::write(out.join("flame.rgba"), &data).unwrap();
        }
        frames.push(IcoFrame::as_png(&data, n, n, ExtendedColorType::Rgba8).unwrap());
    }
    for (name, colors) in [
        ("idle", [[151, 151, 161], [205, 205, 210]]),
        ("recording", [[255, 52, 67], [255, 111, 114]]),
    ] {
        fs::write(out.join(format!("{name}.rgba")), raster(64, colors)).unwrap();
    }
    IcoEncoder::new(fs::File::create(out.join("flare.ico")).unwrap())
        .encode_images(&frames)
        .unwrap();
    let version = env!("CARGO_PKG_VERSION");
    let file_version = concat!(
        env!("CARGO_PKG_VERSION_MAJOR"),
        ",",
        env!("CARGO_PKG_VERSION_MINOR"),
        ",",
        env!("CARGO_PKG_VERSION_PATCH"),
        ",0"
    );
    let resources = format!(
        r#"1 ICON "flare.ico"
1 VERSIONINFO
FILEVERSION {file_version}
PRODUCTVERSION {file_version}
FILEOS 0x00040004
FILETYPE 0x00000001
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904B0"
        BEGIN
            VALUE "FileDescription", "Flare\0"
            VALUE "FileVersion", "{version}\0"
            VALUE "OriginalFilename", "flare.exe\0"
            VALUE "ProductName", "Flare\0"
            VALUE "ProductVersion", "{version}\0"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0409, 1200
    END
END
"#
    );
    fs::write(out.join("flare.rc"), resources).unwrap();
    let target = env::var("TARGET").unwrap();
    let mut rc = find_msvc_tools::find(&target, "rc.exe").unwrap_or_else(|| Command::new("rc.exe"));
    let status = rc
        .current_dir(&out)
        .args(["/nologo", "/fo", "flare.res", "flare.rc"])
        .status()
        .expect("Install the Windows SDK resource compiler");
    assert!(
        status.success(),
        "Could not embed the Flare Windows resources"
    );
    println!(
        "cargo:rustc-link-arg-bin=flare={}",
        out.join("flare.res").display()
    );
}
