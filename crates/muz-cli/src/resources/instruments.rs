//! Inspect the same resolved resources as offline rendering, without hosting
//! third-party code. Only content hashes and numeric references leave here.
use muz_kernels::asset_files::{DeviceAsset, inspect_program, sample_info, visit_device_assets};
use muz_perform::PerformancePlan;
use muz_plugins::{
    PluginDeviceOptions,
    host::{bundle_binary, device_reference},
    read_state_file,
};
use muz_types::{DeviceInstanceSpec, SfzProgramOptions};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::File,
    path::{Path, PathBuf},
};

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn file_hash(path: &Path) -> Option<String> {
    if !path.is_file() {
        return None;
    }
    let mut hash = Sha256::new();
    std::io::copy(&mut File::open(path).ok()?, &mut hash).ok()?;
    Some(format!("{:x}", hash.finalize()))
}

fn plugin(dev: &DeviceInstanceSpec) -> Value {
    let reference = device_reference(dev);
    let mut bundle = None;
    let mut format = None;
    let (state, inline) = match reference {
        Ok(r) => {
            format = Some(format!("{:?}", r.format));
            bundle = bundle_binary(&r.path).and_then(|p| file_hash(&p));
            let opts = PluginDeviceOptions::from_instance(dev, &r);
            (opts.state_path, opts.state_nih_json)
        }
        Err(_) => {
            let extra = dev.extra.as_deref();
            (
                extra
                    .and_then(|e| e.plugin_state_path.as_deref())
                    .filter(|p| !p.is_empty())
                    .map(PathBuf::from),
                extra.and_then(|e| e.plugin_state_nih_json.clone()),
            )
        }
    };
    let state = if let Some(text) = inline.filter(|s| !s.is_empty()) {
        json!({"kind":"inline","sha256":digest(&muz_plugins::encode_nih_plug_state(&text)),"status":"verified"})
    } else if let Some(path) = state {
        match read_state_file(&path) {
            Ok(data) => json!({"kind":"file","sha256":digest(&data),"status":"verified"}),
            Err(_) => json!({"kind":"file","status":"unavailable"}),
        }
    } else {
        Value::Null
    };
    json!({"node":dev.node_id,"device":dev.path,"format":format,"binary_sha256":bundle,
        "status":if bundle.is_some() && state["status"]!="unavailable" {"verified"}else{"unavailable"},
        "state":state,"hosted":false})
}

#[derive(Default)]
struct Samples {
    indices: BTreeMap<PathBuf, usize>,
    rows: Vec<Value>,
}

impl Samples {
    fn reference(&mut self, path: Option<&Path>) -> Value {
        let Some(path) = path else {
            return json!({"status":"unavailable"});
        };
        let i=*self.indices.entry(path.into()).or_insert_with(||{
            let row=match file_hash(path){
                Some(hash)=>match sample_info(path){
                    Ok((rate,frames,silent))=>json!({"sha256":hash,"sample_rate":rate,"frames":frames,"status":if silent{"silent"}else{"verified"}}),
                    Err(_)=>json!({"sha256":hash,"status":"unavailable"}),
                },
                None=>json!({"status":"unavailable"}),
            };
            self.rows.push(row);
            self.rows.len()-1
        });
        json!({"sample":i,"status":self.rows[i]["status"]})
    }

    fn program(&mut self, path: Option<&Path>, opts: Option<&SfzProgramOptions>) -> Value {
        let Some(path) = path else {
            return json!({"kind":"program","status":"unavailable"});
        };
        let mut sources = Vec::new();
        let mut ids = BTreeMap::new();
        let parsed = inspect_program(path, opts, |source, text, overlay| {
            let id = sources.len();
            ids.entry(source.to_owned()).or_insert_with(||{
                sources.push(json!({"kind":if id==0{"program"}else{"include"},"sha256":digest(text.as_bytes()),"overlay":overlay}));
                id
            });
        });
        let articulations=opts.into_iter().flat_map(|o|o.articulations.iter().map(|(name,(key,cc))|
            json!({"id":digest(name.as_bytes()),"default":o.default_articulation.as_ref()==Some(name),"switch":key,"cc":cc})
        )).collect::<Vec<_>>();
        let mut row = json!({"kind":if path.is_dir(){"directory"}else{"program"},"sources":sources,"articulations":articulations});
        match parsed {
            Err(e) => {
                row["status"] = json!("unavailable");
                if let Some(detail) = e
                    .get_ref()
                    .and_then(|e| e.downcast_ref::<muz_kernels::SfzParseError>())
                {
                    row["failure"] = json!({"reason":format!("{:?}",detail.kind),"source":detail.path.as_ref().and_then(|p|ids.get(p)),"line":detail.line});
                }
            }
            Ok(regions) => {
                let mut keys = std::collections::BTreeSet::new();
                let zones = regions
                    .into_iter()
                    .map(|r| {
                        keys.extend(r.switch);
                        let mut zone = match r.sample {
                            Some(p) => self.reference(Some(&p)),
                            None => json!({"status":"silent","explicit":true}),
                        };
                        zone["source"] = json!(r.source.as_ref().and_then(|p| ids.get(p)));
                        zone["line"] = json!(r.line);
                        zone["switch"] = json!(r.switch);
                        zone["range"] =
                            json!(r.range.map(|x| [x.lokey, x.hikey, x.lovel, x.hivel]));
                        zone
                    })
                    .collect::<Vec<_>>();
                row["status"] = json!(if zones.is_empty()
                    || zones.iter().any(|z| z["status"] == "unavailable")
                {
                    "unavailable"
                } else if zones.iter().all(|z| z["status"] == "silent") {
                    "silent"
                } else {
                    "verified"
                });
                row["switches"] = json!(keys);
                row["zones"] = Value::Array(zones);
            }
        }
        row
    }
}

pub(super) fn inventory(plan: &PerformancePlan<'_>) -> Value {
    let mut samples = Samples::default();
    let mut instruments = Vec::new();
    let mut plugins = Vec::new();
    for dev in &plan.topology().devices {
        let dev = muz_score::resolve_device_paths(dev, &plan.workspace().source.root_dir);
        if dev.is_external_plugin() {
            plugins.push(plugin(&dev));
            continue;
        }
        let mut assets = Vec::new();
        visit_device_assets(&dev, |input| {
            assets.push(match input {
                DeviceAsset::Program(path, opts) => samples.program(path.as_deref(), opts),
                DeviceAsset::Impulse(path) => {
                    let mut row = samples.reference(path.as_deref());
                    row["kind"] = json!("impulse");
                    row
                }
                DeviceAsset::Zone(path, z) => {
                    let mut row = samples.reference(path.as_deref());
                    row["kind"] = json!("zone");
                    row["range"] = json!([z.lokey, z.hikey, z.lovel, z.hivel]);
                    row["offset_s"] = json!(z.offset_s);
                    row["end_s"] = json!(z.end_s);
                    row
                }
            })
        });
        if !assets.is_empty() {
            instruments.push(json!({"node":dev.node_id,"device":dev.path,"inputs":assets}));
        }
    }
    json!({"version":1,"instruments":instruments,"samples":samples.rows,"plugins":plugins})
}
