//! Dev-only generator of the embedded reverse-geocoding snapshot
//! (`crates/gallery-library/src/geo/data/geonames.tsv`, format in
//! `gallery_library::geo::dataset`). Reads the GeoNames dump files, already unzipped:
//!
//! ```text
//! gallery-geodata-build --dataset 20261128 \
//!     --cities cities15000.txt --admin1 admin1CodesASCII.txt \
//!     --countries countryInfo.txt [--alternate ru-names.tsv] > geonames.tsv
//! ```
//!
//! `--alternate` takes `alternateNamesV2.txt` or any subset of its lines (only `ru`
//! rows are used). The output is deterministic for the same inputs.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use sha2::{Digest, Sha256};

/// Feature codes of populated places that are not localities in their own right:
/// sections of a city, historical, abandoned, destroyed places, historical capitals.
const EXCLUDED_CODES: [&str; 5] = ["PPLX", "PPLH", "PPLQ", "PPLW", "PPLCH"];

struct Args {
    dataset: String,
    cities: PathBuf,
    admin1: PathBuf,
    countries: PathBuf,
    alternate: Option<PathBuf>,
}

fn parse_args() -> Result<Args, String> {
    let mut map: HashMap<String, String> = HashMap::new();
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let v = it.next().ok_or_else(|| format!("{k} needs a value"))?;
        map.insert(k, v);
    }
    let mut take = |k: &str| map.remove(k);
    let need = |v: Option<String>, k: &str| v.ok_or_else(|| format!("missing {k}"));
    let args = Args {
        dataset: need(take("--dataset"), "--dataset")?,
        cities: need(take("--cities"), "--cities")?.into(),
        admin1: need(take("--admin1"), "--admin1")?.into(),
        countries: need(take("--countries"), "--countries")?.into(),
        alternate: take("--alternate").map(PathBuf::from),
    };
    if let Some(k) = map.keys().next() {
        return Err(format!("unknown argument {k}"));
    }
    if args.dataset.len() != 8 || !args.dataset.bytes().all(|b| b.is_ascii_digit()) {
        return Err("--dataset must be yyyymmdd".into());
    }
    Ok(args)
}

fn sha256_of(path: &PathBuf) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let digest = Sha256::digest(&bytes);
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

fn lines(path: &PathBuf) -> Result<Vec<String>, String> {
    let f = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    BufReader::new(f)
        .lines()
        .map(|l| l.map_err(|e| format!("{}: {e}", path.display())))
        .filter(|l| !matches!(l, Ok(s) if s.starts_with('#') || s.is_empty()))
        .collect()
}

fn clean(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_owned()
}

struct City {
    id: i64,
    name: String,
    ascii: String,
    lat: String,
    lon: String,
    code: String,
    cc: String,
    admin1: String,
    population: i64,
}

/// Picks the Russian name of each GeoNames id: not colloquial or historic; preferred
/// and not short first, then preferred, then not short, then the first listed.
fn russian_names(path: &PathBuf) -> Result<HashMap<i64, String>, String> {
    let f = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut best: HashMap<i64, (u8, String)> = HashMap::new();
    for line in BufReader::new(f).lines() {
        let line = line.map_err(|e| format!("{}: {e}", path.display()))?;
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 8 || f[2] != "ru" {
            continue;
        }
        let Ok(id) = f[1].parse::<i64>() else {
            continue;
        };
        let (preferred, short, colloquial, historic) =
            (f[4] == "1", f[5] == "1", f[6] == "1", f[7] == "1");
        if colloquial || historic || f[3].trim().is_empty() {
            continue;
        }
        let rank = match (preferred, short) {
            (true, false) => 0,
            (true, true) => 1,
            (false, false) => 2,
            (false, true) => 3,
        };
        let name = clean(f[3]);
        match best.get(&id) {
            Some((r, _)) if *r <= rank => {}
            _ => {
                best.insert(id, (rank, name));
            }
        }
    }
    Ok(best.into_iter().map(|(k, (_, v))| (k, v)).collect())
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    let ru = match &args.alternate {
        Some(p) => russian_names(p)?,
        None => HashMap::new(),
    };
    let ru_of = |id: i64| ru.get(&id).cloned().unwrap_or_default();

    let mut cities = Vec::new();
    for l in lines(&args.cities)? {
        let f: Vec<&str> = l.split('\t').collect();
        if f.len() != 19 {
            return Err(format!("cities: {} columns in {l:?}", f.len()));
        }
        if f[6] != "P" || EXCLUDED_CODES.contains(&f[7]) {
            continue;
        }
        cities.push(City {
            id: f[0]
                .parse()
                .map_err(|_| format!("cities: bad id {:?}", f[0]))?,
            name: clean(f[1]),
            ascii: clean(f[2]),
            lat: f[4].to_owned(),
            lon: f[5].to_owned(),
            code: f[7].to_owned(),
            cc: f[8].to_owned(),
            admin1: f[10].to_owned(),
            population: f[14].parse().unwrap_or(0),
        });
    }
    cities.sort_by_key(|c| c.id);

    // The representative place of a group: a place with one of `codes`, else the most
    // populous one (ties: lowest id).
    let pick = |members: &[&City], codes: &[&str]| -> Option<(String, String)> {
        let best = |it: &mut dyn Iterator<Item = &&City>| {
            it.max_by_key(|c| (c.population, -c.id))
                .map(|c| (c.lat.clone(), c.lon.clone()))
        };
        best(&mut members.iter().filter(|c| codes.contains(&c.code.as_str())))
            .or_else(|| best(&mut members.iter()))
    };

    let mut by_country: BTreeMap<&str, Vec<&City>> = BTreeMap::new();
    let mut by_admin: BTreeMap<(&str, &str), Vec<&City>> = BTreeMap::new();
    for c in &cities {
        by_country.entry(&c.cc).or_default().push(c);
        if !c.admin1.is_empty() {
            by_admin.entry((&c.cc, &c.admin1)).or_default().push(c);
        }
    }

    let mut out = String::new();
    out.push_str("#gallery-geodata 1\n");
    out.push_str(&format!("#dataset {}\n", args.dataset));
    out.push_str(
        "#attribution Place names: GeoNames (https://www.geonames.org/), licensed under CC BY 4.0\n",
    );
    for p in [&args.cities, &args.admin1, &args.countries]
        .into_iter()
        .chain(args.alternate.as_ref())
    {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("?");
        out.push_str(&format!("#source {name} sha256={}\n", sha256_of(p)?));
    }

    let mut countries: BTreeMap<String, (i64, String)> = BTreeMap::new();
    for l in lines(&args.countries)? {
        let f: Vec<&str> = l.split('\t').collect();
        if f.len() < 17 {
            return Err(format!("countries: {} columns in {l:?}", f.len()));
        }
        let id = f[16]
            .parse()
            .map_err(|_| format!("countries: bad geonameid {:?}", f[16]))?;
        countries.insert(f[0].to_owned(), (id, clean(f[4])));
    }
    for (cc, members) in &by_country {
        let (id, name) = countries
            .get(*cc)
            .ok_or_else(|| format!("country {cc} of a city is not in countryInfo"))?;
        let Some((lat, lon)) = pick(members, &["PPLC"]) else {
            continue;
        };
        out.push_str(&format!(
            "K\t{cc}\t{id}\t{lat}\t{lon}\t{name}\t{}\n",
            ru_of(*id)
        ));
    }

    let mut admins: Vec<(String, String, i64, String)> = Vec::new();
    for l in lines(&args.admin1)? {
        let f: Vec<&str> = l.split('\t').collect();
        if f.len() != 4 {
            return Err(format!("admin1: {} columns in {l:?}", f.len()));
        }
        let Some((cc, code)) = f[0].split_once('.') else {
            return Err(format!("admin1: bad key {:?}", f[0]));
        };
        let id = f[3]
            .parse()
            .map_err(|_| format!("admin1: bad geonameid {:?}", f[3]))?;
        admins.push((cc.to_owned(), code.to_owned(), id, clean(f[1])));
    }
    admins.sort();
    for (cc, code, id, name) in &admins {
        let Some(members) = by_admin.get(&(cc.as_str(), code.as_str())) else {
            continue;
        };
        if !by_country.contains_key(cc.as_str()) {
            continue;
        }
        let Some((lat, lon)) = pick(members, &["PPLA", "PPLC"]) else {
            continue;
        };
        out.push_str(&format!(
            "A\t{cc}\t{code}\t{id}\t{lat}\t{lon}\t{name}\t{}\n",
            ru_of(*id)
        ));
    }

    for c in &cities {
        let ascii = if c.ascii == c.name { "" } else { &c.ascii };
        out.push_str(&format!(
            "P\t{}\t{}\t{}\t{}\t{}\t{}\t{ascii}\t{}\n",
            c.id,
            c.lat,
            c.lon,
            c.cc,
            c.admin1,
            c.name,
            ru_of(c.id)
        ));
    }
    std::io::stdout()
        .lock()
        .write_all(out.as_bytes())
        .map_err(|e| format!("writing: {e}"))
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("gallery-geodata-build: {e}");
            ExitCode::FAILURE
        }
    }
}
