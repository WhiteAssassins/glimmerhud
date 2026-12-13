//! User configuration: `$XDG_CONFIG_HOME/glimmerhud/glimmerhud.conf`, then
//! `~/.config/glimmerhud/glimmerhud.conf` (or only `$GLIMMERHUD_CONFIG`), simple `key = value` lines. Read once, when the game starts.

use std::path::PathBuf;
use std::sync::LazyLock;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Corner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Field {
    Fps,
    Frametime,
    Gpu,
    GpuTemp,
    Vram,
    Cpu,
    CpuTemp,
    Ram,
}

#[derive(Debug)]
pub struct Config {
    pub corner: Corner,
    pub scale: f32,
    pub opacity: f32,
    pub fields: Vec<Field>,
    pub toggle_key: String,
    pub start_hidden: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            corner: Corner::TopLeft,
            scale: 1.0,
            opacity: 0.88,
            fields: vec![
                Field::Fps,
                Field::Frametime,
                Field::Gpu,
                Field::GpuTemp,
                Field::Vram,
                Field::Cpu,
                Field::CpuTemp,
                Field::Ram,
            ],
            toggle_key: "Shift_R+F12".into(),
            start_hidden: false,
        }
    }
}

static CONFIG: LazyLock<Config> = LazyLock::new(Config::load);

pub fn get() -> &'static Config {
    &CONFIG
}

fn paths() -> Vec<PathBuf> {
    paths_from(|k| std::env::var_os(k))
}

/// Config files to try, in order. `$XDG_CONFIG_HOME` counts only when absolute (the XDG
/// spec says to ignore an empty or relative value). Inside Flatpak Steam it points to
/// `~/.var/app/com.valvesoftware.Steam/config`, so `~/.config` is tried after it.
fn paths_from(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Vec<PathBuf> {
    if let Some(p) = var("GLIMMERHUD_CONFIG").filter(|p| !p.is_empty()) {
        return vec![p.into()];
    }
    let xdg = var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    let home = var("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map(|h| h.join(".config"));
    let mut out: Vec<PathBuf> = Vec::new();
    for base in xdg.into_iter().chain(home) {
        let p = base.join("glimmerhud/glimmerhud.conf");
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

impl Config {
    fn load() -> Self {
        Self::load_from(&paths())
    }

    /// Reads the first of `paths` that exists.
    fn load_from(paths: &[PathBuf]) -> Self {
        let mut cfg = Config::default();
        if let Some(text) = paths.iter().find_map(|p| std::fs::read_to_string(p).ok()) {
            let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
            for line in cfg.apply(text) {
                warn!("glimmerhud: ignoring invalid config line: {line}");
            }
        }
        cfg
    }

    /// Applies `key = value` lines; returns the lines it had to ignore.
    fn apply<'a>(&mut self, text: &'a str) -> Vec<&'a str> {
        let mut ignored = Vec::new();
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                ignored.push(line);
                continue;
            };
            let (key, value) = (key.trim(), value.trim());
            let ok = match key {
                "position" => parse_corner(value).map(|c| self.corner = c).is_some(),
                "scale" => parse_f32(value, 0.5, 4.0).map(|v| self.scale = v).is_some(),
                "opacity" => parse_f32(value, 0.1, 1.0)
                    .map(|v| self.opacity = v)
                    .is_some(),
                "fields" => parse_fields(value).map(|f| self.fields = f).is_some(),
                "toggle_key" => {
                    self.toggle_key = value.to_string();
                    true
                }
                "start_hidden" => parse_bool(value).map(|b| self.start_hidden = b).is_some(),
                _ => false,
            };
            if !ok {
                ignored.push(line);
            }
        }
        ignored
    }
}

fn parse_corner(v: &str) -> Option<Corner> {
    Some(match v {
        "top-left" => Corner::TopLeft,
        "top-right" => Corner::TopRight,
        "bottom-left" => Corner::BottomLeft,
        "bottom-right" => Corner::BottomRight,
        _ => return None,
    })
}

fn parse_f32(v: &str, min: f32, max: f32) -> Option<f32> {
    v.parse::<f32>().ok().filter(|x| (min..=max).contains(x))
}

fn parse_bool(v: &str) -> Option<bool> {
    match v {
        "true" | "1" | "yes" => Some(true),
        "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

fn parse_fields(v: &str) -> Option<Vec<Field>> {
    v.split(',')
        .map(|f| {
            Some(match f.trim() {
                "fps" => Field::Fps,
                "frametime" => Field::Frametime,
                "gpu" => Field::Gpu,
                "gpu_temp" => Field::GpuTemp,
                "vram" => Field::Vram,
                "cpu" => Field::Cpu,
                "cpu_temp" => Field::CpuTemp,
                "ram" => Field::Ram,
                _ => return None,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_ignored_lines() {
        let mut c = Config::default();
        let bad = c.apply("scale = 2\nnada\nposition = middle\nfoo = 1\n# solo comentario\n");
        assert_eq!(bad, ["nada", "position = middle", "foo = 1"]);
        assert_eq!(c.scale, 2.0);
    }

    #[test]
    fn every_corner_and_field_and_bool() {
        for (s, c) in [
            ("top-left", Corner::TopLeft),
            ("top-right", Corner::TopRight),
            ("bottom-left", Corner::BottomLeft),
            ("bottom-right", Corner::BottomRight),
        ] {
            assert_eq!(parse_corner(s), Some(c));
        }
        assert_eq!(
            parse_fields("fps,frametime,gpu,gpu_temp,vram,cpu,cpu_temp,ram"),
            Some(vec![
                Field::Fps,
                Field::Frametime,
                Field::Gpu,
                Field::GpuTemp,
                Field::Vram,
                Field::Cpu,
                Field::CpuTemp,
                Field::Ram,
            ])
        );
        for t in ["true", "1", "yes"] {
            assert_eq!(parse_bool(t), Some(true));
        }
        for f in ["false", "0", "no"] {
            assert_eq!(parse_bool(f), Some(false));
        }
        assert_eq!(parse_bool("maybe"), None);
    }

    #[test]
    fn config_path_precedence() {
        let env = |vars: &'static [(&'static str, &'static str)]| {
            move |k: &str| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| v.into())
        };
        static ALL: [(&str, &str); 3] = [
            ("GLIMMERHUD_CONFIG", "/x/a.conf"),
            ("XDG_CONFIG_HOME", "/xdg"),
            ("HOME", "/home/u"),
        ];
        let p = |s: &[&str]| s.iter().map(PathBuf::from).collect::<Vec<_>>();
        assert_eq!(paths_from(env(&ALL)), p(&["/x/a.conf"]));
        assert_eq!(
            paths_from(env(&ALL[1..])),
            p(&[
                "/xdg/glimmerhud/glimmerhud.conf",
                "/home/u/.config/glimmerhud/glimmerhud.conf"
            ])
        );
        assert_eq!(
            paths_from(env(&ALL[2..])),
            p(&["/home/u/.config/glimmerhud/glimmerhud.conf"])
        );
        static SAME: [(&str, &str); 2] =
            [("XDG_CONFIG_HOME", "/home/u/.config"), ("HOME", "/home/u")];
        assert_eq!(
            paths_from(env(&SAME)),
            p(&["/home/u/.config/glimmerhud/glimmerhud.conf"])
        );
        static BAD: [(&str, &str); 3] = [
            ("GLIMMERHUD_CONFIG", ""),
            ("XDG_CONFIG_HOME", ""),
            ("HOME", "/home/u"),
        ];
        assert_eq!(
            paths_from(env(&BAD)),
            p(&["/home/u/.config/glimmerhud/glimmerhud.conf"]),
            "empty values count as unset"
        );
        static REL: [(&str, &str); 1] = [("XDG_CONFIG_HOME", "conf")];
        assert!(paths_from(env(&REL)).is_empty());
        assert!(paths_from(env(&[])).is_empty());
        assert_eq!(paths(), paths_from(|k| std::env::var_os(k)));
    }

    #[test]
    fn loads_from_file_or_defaults() {
        let p = std::env::temp_dir().join(format!("glimmerhud-conf-{}", std::process::id()));
        let missing = p.with_extension("missing");
        std::fs::write(&p, "\u{feff}position = top-right\nscale = 2\n").unwrap();
        let c = Config::load_from(&[missing.clone(), p.clone()]);
        std::fs::remove_file(&p).unwrap();
        assert_eq!(
            (c.corner, c.scale),
            (Corner::TopRight, 2.0),
            "first existing file, BOM skipped"
        );
        let d = Config::load_from(&[p, missing]);
        assert_eq!((d.corner, d.scale), (Corner::TopLeft, 1.0));
        assert_eq!(Config::load_from(&[]).corner, Corner::TopLeft);
    }

    #[test]
    fn parses_all_keys_and_ignores_bad_lines() {
        let mut c = Config::default();
        c.apply(
            "# comentario\nposition = bottom-right\nscale=1.5\nopacity = 0.6 # fin\n\
             fields = fps, vram ,cpu_temp\ntoggle_key = Control_L+F10\nstart_hidden = yes\n\
             scale = 99\nnada\nposition = middle\n",
        );
        assert_eq!(c.corner, Corner::BottomRight);
        assert_eq!(c.scale, 1.5);
        assert_eq!(c.opacity, 0.6);
        assert_eq!(c.fields, vec![Field::Fps, Field::Vram, Field::CpuTemp]);
        assert_eq!(c.toggle_key, "Control_L+F10");
        assert!(c.start_hidden);
    }

    #[test]
    fn rejects_unknown_field_list() {
        let mut c = Config::default();
        c.apply("fields = fps, watts");
        assert_eq!(c.fields, Config::default().fields);
    }
}
