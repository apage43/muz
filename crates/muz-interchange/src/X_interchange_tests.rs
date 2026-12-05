use muz_score::compile_source_str;

#[test]
fn dump() {
    let src = std::fs::read_to_string("/tmp/claude-1000/-home-aaron--claude-spares-spare-d1r23D/3cefd670-e5ed-4c6d-83f8-fdaf2529b906/scratchpad/wf/export-fidelity/p2/sends.mz").unwrap();
    let ws = compile_source_str("s.mz", &src).unwrap();
    for d in &ws.topology.devices { println!("{:?} {} {} {:?} {:?}", d.node_id, d.path, d.spec.type_id, d.spec.category, d.param_values); for p in &d.spec.params { println!("    {} {} {}", p.index.0, p.id, p.default_value); } }
    for e in &ws.topology.edges { println!("{e:?}"); }
    for t in &ws.topology.tracks { println!("{t:?}"); }
    for b in &ws.topology.buses { println!("{b:?}"); }
    println!("{:?}", ws.part_performance);
}
