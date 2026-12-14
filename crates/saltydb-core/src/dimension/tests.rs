use super::*;

fn period() -> Dimension {
    let mut d = Dimension::new("Period").unwrap();
    for m in ["Jan", "Feb", "Mar"] {
        d.add_element("Period", m, ElementType::Numeric).unwrap();
    }
    d.add_element("Period", "Q1", ElementType::Consolidated).unwrap();
    for m in ["Jan", "Feb", "Mar"] {
        d.add_edge("Period", "Q1", m, 1.0).unwrap();
    }
    d
}

/// A consolidation whose leaves each count once is marked so with its
/// leaves, the first time they are listed and each time after; a
/// weight other than 1, or a leaf reached twice, takes the mark away,
/// also from the consolidations above, as soon as the hierarchy changes.
#[test]
fn a_consolidation_of_leaves_counted_once_is_marked() {
    let mut d = period();
    let (q1, jan) = (d.lookup("Period", "Q1").unwrap(), d.lookup("Period", "Jan").unwrap());
    assert!(d.leaf_weights(q1).unit() && d.leaf_weights(q1).unit() && d.leaf_weights(jan).unit());
    d.add_element("Period", "Year", ElementType::Consolidated).unwrap();
    d.add_edge("Period", "Year", "Q1", 1.0).unwrap();
    let year = d.lookup("Period", "Year").unwrap();
    assert!(d.leaf_weights(year).unit());
    // A leaf reached by two paths counts twice in the total above.
    d.add_edge("Period", "Year", "Jan", 1.0).unwrap();
    assert!(d.leaf_weights(q1).unit() && !d.leaf_weights(year).unit());
    assert_eq!(d.leaf_weights(year).iter().find(|(e, _)| *e == jan).unwrap().1, 2.0);
    // A weight that is not 1, beneath both.
    d.add_element("Period", "Returns", ElementType::Numeric).unwrap();
    d.add_edge("Period", "Q1", "Returns", -1.0).unwrap();
    assert!(!d.leaf_weights(q1).unit() && !d.leaf_weights(q1).unit() && !d.leaf_weights(year).unit());
    assert!(LeafWeights::None.unit());
}

/// A dimension changed twice in one transaction is changed in place the
/// second time: what was worked out in between is forgotten.
#[test]
fn a_change_in_place_forgets_what_was_worked_out() {
    let mut d = period();
    let q1 = d.lookup("Period", "Q1").unwrap();
    assert_eq!(d.leaf_weights(q1).len(), 3);
    assert_eq!(d.default_hierarchy().unwrap().structure(), 0);
    d.add_element("Period", "Apr", ElementType::Numeric).unwrap();
    d.add_element("Period", "Half", ElementType::Consolidated).unwrap();
    d.add_edge("Period", "Q1", "Half", 1.0).unwrap();
    d.add_edge("Period", "Half", "Apr", 1.0).unwrap();
    assert_eq!(d.leaf_weights(q1).len(), 4);
    assert_eq!(d.default_hierarchy().unwrap().structure(), 2);
}

/// A leaf's name is keyed once for the dimension and every hierarchy
/// the leaf is in, as built and as read back from a checkpoint; a name
/// written as its key is shares its text with the key too; and an
/// element's parents take no block of their own.
#[test]
fn a_leaf_is_keyed_once_for_all_its_hierarchies() {
    let mut d = Dimension::new("Berth").unwrap();
    d.add_hierarchy("By Quay").unwrap();
    for h in ["Berth", "By Quay"] {
        d.add_element(h, "North Mooring", ElementType::Numeric).unwrap();
        d.add_element(h, "south", ElementType::Numeric).unwrap();
    }
    let check = |d: &Dimension| {
        for (name, key) in [("North Mooring", "northmooring"), ("south", "south")] {
            let held = d.leaves.get_key(key).unwrap().as_str().as_ptr();
            assert_eq!(d.hierarchies.len(), 3);
            for h in d.hierarchies.values() {
                // (Leaves are named by the dimension alone.)
                assert!(h.by_name.get_key(key).is_none(), "{name} in {}", h.name);
                assert_eq!(d.find_in(h, name), d.leaves.get(key).copied(), "{name} in {}", h.name);
            }
            let id = d.lookup("Berth", name).unwrap();
            assert_eq!(d.element_name(id), name);
            assert_eq!(d.element_name(id).as_ptr() == held, name == key);
        }
    };
    check(&d);
    check(&DimensionBuilder::rebuilt(&d));
    assert_eq!(std::mem::size_of::<Parents>(), std::mem::size_of::<Vec<ElementId>>());
}

/// Leaves are named by the dimension and found in a hierarchy by
/// membership: one taken out of a hierarchy is no longer found there, a
/// name a hierarchy has already is refused, and a leaf made a
/// consolidation is found by name in each hierarchy that has it.
#[test]
fn leaves_are_found_in_a_hierarchy_by_membership() {
    let mut d = Dimension::new("Berth").unwrap();
    d.add_hierarchy("By Quay").unwrap();
    for h in ["Berth", "By Quay"] {
        for l in ["North", "South"] {
            d.add_element(h, l, ElementType::Numeric).unwrap();
        }
    }
    assert!(d.add_element("By Quay", "north", ElementType::Numeric).is_err(), "a name the hierarchy has");
    d.remove_element("By Quay", "South").unwrap();
    assert!(d.lookup("By Quay", "South").is_err());
    assert!(d.lookup("Berth", "South").is_ok());
    // A leaf of Berth alone under which another goes is a consolidation.
    d.add_element("Berth", "East", ElementType::Numeric).unwrap();
    d.add_element("Berth", "Pier", ElementType::Numeric).unwrap();
    d.add_edge("Berth", "East", "Pier", 1.0).unwrap();
    let east = d.lookup("Berth", "East").unwrap();
    assert_eq!(d.element_type(east), ElementType::Consolidated);
    assert_eq!(d.find_in(d.hierarchy("Berth").unwrap(), "EAST"), Some(east));
    assert!(d.lookup("By Quay", "East").is_err() && d.lookup("Leaves", "East").is_err());
    assert!(d.hierarchy("Berth").unwrap().by_name.get(&NameKey::new("pier")).is_none(), "a leaf");
}

/// An element names the hierarchy owning it in four bytes (an element
/// takes 24 bytes, it took 40), kept through a leaf made a consolidation,
/// an image's pieces and their bytes, and an earlier state of the
/// dimension.
#[test]
fn an_element_names_its_owning_hierarchy_in_four_bytes() {
    assert_eq!(std::mem::size_of::<ElementEntry>(), 24);
    let mut d = Dimension::new("Berth").unwrap();
    d.add_hierarchy("By Quay").unwrap();
    for l in ["North", "South"] {
        d.add_element("By Quay", l, ElementType::Numeric).unwrap();
    }
    let quay = d.add_element("By Quay", "All Quays", ElementType::Consolidated).unwrap();
    d.add_edge("By Quay", "All Quays", "North", 1.0).unwrap();
    // A leaf of one hierarchy alone made a consolidation is that hierarchy's.
    d.add_element("Berth", "East", ElementType::Numeric).unwrap();
    d.add_element("Berth", "Pier", ElementType::Numeric).unwrap();
    d.add_edge("Berth", "East", "Pier", 1.0).unwrap();
    let east = d.lookup("Berth", "East").unwrap();
    let north = d.lookup("By Quay", "North").unwrap();
    let owner = |d: &Dimension, id| d.element(id).unwrap().hierarchy.map(|o| o.as_str().to_string());
    let owning = |d: &Dimension, id| d.owning_hierarchy(id).unwrap().name().to_string();
    assert_eq!(owner(&d, quay).as_deref(), Some("byquay"));
    assert_eq!(owner(&d, east).as_deref(), Some("berth"));
    assert_eq!(owner(&d, north), None);
    assert_eq!((owning(&d, quay), owning(&d, east)), ("By Quay".to_string(), "Berth".to_string()));
    let rebuilt = DimensionBuilder::rebuilt(&d);
    assert_eq!(owner(&rebuilt, quay).as_deref(), Some("byquay"));
    assert_eq!(owning(&rebuilt, quay), "By Quay");
    assert_eq!(rebuilt.element_as_in(&d, quay), Some(quay));
    assert_eq!(rebuilt.element_like(quay, "All Quays", ElementType::Consolidated, None), None, "a leaf it is not");
    let mut bytes = Vec::new();
    ciborium::into_writer(&d.element(quay).unwrap(), &mut bytes).unwrap();
    let back: ElementEntry = ciborium::from_reader(&bytes[..]).unwrap();
    assert_eq!(back.hierarchy, d.element(quay).unwrap().hierarchy);
    assert!(bytes.windows(6).any(|w| w == b"byquay"), "written as the name");
}

/// The members of a hierarchy are the elements put in and not taken
/// out, in the order they were put in, and a copy changes apart.
#[test]
fn members_come_and_go() {
    let mut m: Members = [5, 70_000, 5, 64].into_iter().collect();
    assert_eq!((m.len(), m.iter().copied().collect::<Vec<_>>()), (3, vec![5, 70_000, 64]));
    assert!(m.contains(&5) && m.contains(&64) && m.contains(&70_000));
    assert!(!m.contains(&0) && !m.contains(&63) && !m.contains(&65) && !m.contains(&4_000_000));
    let before = m.clone();
    m.shift_remove(&70_000);
    m.shift_remove(&9);
    m.insert(6);
    assert_eq!(m.iter().copied().collect::<Vec<_>>(), vec![5, 64, 6]);
    assert!(!m.contains(&70_000) && m.contains(&6));
    assert!(before.contains(&70_000) && !before.contains(&6) && before.len() == 3);
}

/// An element's parents are the ones it was given, in their order,
/// whether it has one (held in the table) or several (held beside it),
/// through every way they come and go.
#[test]
fn parents_are_kept_in_order_as_they_come_and_go() {
    let mut t = ParentTable::default();
    assert!(t.of(7).is_empty());
    t.add(7, 3);
    assert_eq!(t.of(7), &[3]);
    t.add(7, 9);
    t.add(7, 5);
    assert_eq!(t.of(7), &[3, 9, 5]);
    t.remove(7, 4);
    t.remove(7, 3);
    assert_eq!(t.of(7), &[9, 5]);
    t.remove(7, 9);
    assert_eq!((t.of(7), t.several.len()), (&[5][..], 0));
    t.remove(7, 6);
    assert_eq!(t.of(7), &[5]);
    t.remove(7, 5);
    assert!(t.of(7).is_empty() && t.of(2).is_empty() && t.of(4000).is_empty());
    t.add(2, 8);
    t.add(2, 1);
    assert_eq!((t.take(2).as_slice(), t.of(2), t.several.len()), (&[8, 1][..], &[][..], 0));
    t.add(2, 6);
    assert_eq!((t.take(2).as_slice(), t.take(2).len(), t.take(90).len()), (&[6][..], 0, 0));
    // A copy shares the table and changes apart.
    t.add(1500, 2);
    let mut copy = t.clone();
    copy.add(1500, 4);
    copy.add(3, 1);
    assert_eq!((t.of(1500), copy.of(1500), t.of(3).len(), copy.of(3)), (&[2][..], &[2, 4][..], 0, &[1][..]));
}

/// A copy and its original share their parts and change apart.
#[test]
fn copies_change_apart() {
    let mut d = Dimension::new("Big").unwrap();
    d.add_element("Big", "All", ElementType::Consolidated).unwrap();
    for i in 0..5000 {
        d.add_element("Big", &format!("e{i}"), ElementType::Numeric).unwrap();
        d.add_edge("Big", "All", &format!("e{i}"), 1.0).unwrap();
    }
    d.add_attribute("Label", AttributeKind::Alias).unwrap();
    let e7 = d.lookup("Big", "e7").unwrap();
    d.set_attribute(e7, "Label", Some(AttrValue::Text("seven".into())), false).unwrap();
    let before = d.clone();
    d.add_element("Big", "new", ElementType::Numeric).unwrap();
    d.add_edge("Big", "All", "new", 2.0).unwrap();
    d.remove_edge("Big", "All", "e9").unwrap();
    assert!(d.remove_element("Big", "e7").unwrap().is_some());
    let all = d.lookup("Big", "All").unwrap();
    assert_eq!(d.leaf_weights(all).len(), 4999);
    assert!(d.lookup("Big", "seven").is_err());
    assert!(d.lookup("Big", "e7").is_err());
    assert!(d.lookup("Big", "NEW").is_ok());
    assert_eq!(d.default_hierarchy().unwrap().len(), 5001);
    // The original is as it was.
    assert_eq!(before.leaf_weights(all).len(), 5000);
    assert_eq!(before.lookup("Big", "seven").unwrap(), e7);
    assert!(before.lookup("Big", "new").is_err());
    assert_eq!(before.default_hierarchy().unwrap().len(), 5001);
    let e9 = before.lookup("Big", "e9").unwrap();
    assert_eq!(before.default_hierarchy().unwrap().parents(e9), &[all]);
    assert!(d.default_hierarchy().unwrap().parents(e9).is_empty());
}

/// A consolidation whose leaves all count once holds their ids alone,
/// and consolidations over the same leaves share one list: a total of
/// one child, the same rollup in another hierarchy. Other weights keep
/// their weights.
#[test]
fn leaf_lists_of_unit_weights_are_ids_held_once() {
    let mut d = Dimension::new("D").unwrap();
    d.add_hierarchy("Alt").unwrap();
    for h in ["D", "Alt"] {
        for c in ["Total", "Sub"] {
            d.add_element(h, c, ElementType::Consolidated).unwrap();
        }
        for l in ["a", "b", "c"] {
            d.add_element(h, l, ElementType::Numeric).unwrap();
            d.add_edge(h, "Sub", l, 1.0).unwrap();
        }
        d.add_edge(h, "Total", "Sub", 1.0).unwrap();
    }
    d.add_element("Alt", "Net", ElementType::Consolidated).unwrap();
    d.add_edge("Alt", "Net", "a", 1.0).unwrap();
    d.add_edge("Alt", "Net", "b", -1.0).unwrap();
    let list = |h: &str, n: &str| d.leaf_weights(d.lookup(h, n).unwrap());
    let (LeafWeights::Unit(total), LeafWeights::Unit(sub), LeafWeights::Unit(alt)) =
        (list("D", "Total"), list("D", "Sub"), list("Alt", "Total"))
    else {
        panic!("lists of ids");
    };
    assert_eq!(total.len(), 3);
    assert!(Arc::ptr_eq(&total, &sub), "a total of one child");
    assert!(Arc::ptr_eq(&total, &alt), "the same rollup in another hierarchy");
    let net = list("Alt", "Net");
    assert!(matches!(net, LeafWeights::Weighted(_)) && !net.unit());
    let (a, b) = (d.lookup("D", "a").unwrap(), d.lookup("D", "b").unwrap());
    assert_eq!(net.to_vec(), vec![(a, 1.0), (b, -1.0)]);
    assert_eq!((net.weight_of(b), net.position(b), net.weight_of(9999)), (Some(-1.0), Some(1), None));
    let one = list("D", "a");
    assert_eq!((one.len(), one.get(0), one.unit_ids()), (1, (a, 1.0), Some(&[a][..])));
}

#[test]
fn leaf_expansion_with_weights() {
    let mut d = period();
    d.add_element("Period", "Net", ElementType::Consolidated).unwrap();
    d.add_edge("Period", "Net", "Q1", 1.0).unwrap();
    d.add_edge("Period", "Net", "Jan", -1.0).unwrap();
    let net = d.lookup("Period", "net").unwrap();
    let w = d.leaf_weights(net);
    let jan = d.lookup("Period", "Jan").unwrap();
    // Jan appears via Q1 (+1) and directly (-1) => 0.
    assert_eq!(w.iter().find(|(e, _)| *e == jan).unwrap().1, 0.0);
    assert_eq!(w.len(), 3);
    assert_eq!(d.default_hierarchy().unwrap().level(net), 2);
}

#[test]
fn levels_taken_at_once_are_the_levels_asked_one_by_one() {
    let mut d = period();
    d.add_element("Period", "Net", ElementType::Consolidated).unwrap();
    d.add_edge("Period", "Net", "Q1", 1.0).unwrap();
    d.add_element("Period", "Hollow", ElementType::Consolidated).unwrap();
    let ids: Vec<ElementId> = d.default_hierarchy().unwrap().members().collect();
    let one_by_one: Vec<u32> = ids.iter().map(|id| d.element_level(d.default_hierarchy().unwrap(), *id)).collect();
    let h = d.default_hierarchy().unwrap();
    let levels = d.levels(h);
    assert_eq!(ids.iter().map(|id| levels.of(*id)).collect::<Vec<_>>(), one_by_one);
    assert_eq!(levels.max(), 2);
    assert_eq!(levels.of(d.lookup("Period", "Hollow").unwrap()), 1);
    // A change forgets them.
    d.add_element("Period", "Top", ElementType::Consolidated).unwrap();
    d.add_edge("Period", "Top", "Net", 1.0).unwrap();
    let h = d.default_hierarchy().unwrap();
    assert_eq!(d.levels(h).max(), 3);
    assert_eq!(d.element_level(h, d.lookup("Period", "Net").unwrap()), 2);
}

#[test]
fn cycles_and_duplicates_rejected() {
    let mut d = period();
    d.add_element("Period", "Year", ElementType::Consolidated).unwrap();
    d.add_edge("Period", "Year", "Q1", 1.0).unwrap();
    assert!(matches!(d.add_edge("Period", "Q1", "Year", 1.0), Err(Error::Cycle { .. })));
    assert!(d.add_edge("Period", "Q1", "Q1", 1.0).is_err());
    assert!(matches!(d.add_edge("Period", "Year", "Q1", 2.0), Err(Error::DuplicateEdge { .. })));
    d.set_edge_weight("Period", "Year", "Q1", 0.5).unwrap();
    assert_eq!(d.default_hierarchy().unwrap().children(d.lookup("Period", "Year").unwrap())[0].1, 0.5);
}

#[test]
fn numeric_parent_becomes_consolidated() {
    let mut d = period();
    let jan = d.lookup("Period", "Jan").unwrap();
    assert_eq!(d.add_edge("Period", "Jan", "Feb", 1.0).unwrap(), Some(jan));
    assert_eq!(d.element_type(jan), ElementType::Consolidated);
}

#[test]
fn leaves_shared_across_hierarchies() {
    let mut d = period();
    assert_eq!(d.all_leaves_hierarchy_name(), "");
    d.add_hierarchy("Alt").unwrap();
    assert_eq!(d.all_leaves_hierarchy_name(), "Leaves");
    assert_eq!(d.hierarchies().last().unwrap().len(), 3);
    let jan_alt = d.add_element("Alt", "jan", ElementType::Numeric).unwrap();
    assert_eq!(jan_alt, d.lookup("Period", "Jan").unwrap());
    let q1_alt = d.add_element("Alt", "Q1", ElementType::Consolidated).unwrap();
    assert_ne!(q1_alt, d.lookup("Period", "Q1").unwrap());
    assert!(matches!(d.add_element("Alt", "Feb", ElementType::String), Err(Error::LeafTypeConflict(_))));
    let x = d.add_element("Leaves", "X", ElementType::Numeric).unwrap();
    assert!(d.lookup("Period", "X").is_err());
    assert_eq!(d.add_element("Period", "X", ElementType::Numeric).unwrap(), x);
    assert!(matches!(d.add_element("Leaves", "Q", ElementType::Consolidated), Err(Error::LeavesConsolidation)));
    assert!(matches!(d.add_element("Leaves", "Q1", ElementType::Numeric), Err(Error::LeafConsolidation(_))));
    assert!(matches!(d.add_element("Alt", "Feb", ElementType::Consolidated), Err(Error::LeafConsolidation(_))));
    // It stays in `Leaves`, and is the same when it is put back.
    assert_eq!(d.remove_element("Alt", "Jan").unwrap(), None);
    assert_eq!(d.remove_element("Period", "Jan").unwrap(), None);
    assert_eq!(d.hierarchy("Leaves").unwrap().len(), 4);
    assert_eq!(d.add_element("Period", "Jan", ElementType::Numeric).unwrap(), jan_alt);
    assert_eq!(d.remove_element("Leaves", "Jan").unwrap(), Some(jan_alt));
    assert!(d.lookup("Period", "Jan").is_err());
    assert_eq!(d.hierarchy("Leaves").unwrap().len(), 3);
    d.remove_hierarchy("Alt").unwrap();
    // Like the reference server, Leaves stays once created.
    assert_eq!(d.all_leaves_hierarchy_name(), "Leaves");
}

#[test]
fn structure_balanced_vs_unbalanced() {
    let mut d = period();
    assert_eq!(d.default_hierarchy().unwrap().structure(), 0);
    d.add_element("Period", "Note", ElementType::String).unwrap();
    assert_eq!(d.default_hierarchy().unwrap().structure(), 2);
}

#[test]
fn numeric_attribute_on_consolidation_and_alias() {
    let mut d = period();
    d.add_attribute("Days", AttributeKind::Numeric).unwrap();
    d.add_attribute("Long", AttributeKind::Alias).unwrap();
    let q1 = d.lookup("Period", "Q1").unwrap();
    d.set_attribute(q1, "Days", Some(AttrValue::Number(90.0)), false).unwrap();
    assert_eq!(d.attribute_value("days", q1), Some(&AttrValue::Number(90.0)));
    let jan = d.lookup("Period", "Jan").unwrap();
    d.set_attribute(jan, "Long", Some(AttrValue::Text("January".into())), false).unwrap();
    assert_eq!(d.lookup("Period", "january").unwrap(), jan);
    let feb = d.lookup("Period", "Feb").unwrap();
    assert!(d.set_attribute(feb, "Long", Some(AttrValue::Text("Mar".into())), false).is_err());
}

#[test]
fn snapshot_roundtrip() {
    let mut d = period();
    d.add_attribute("Days", AttributeKind::Numeric).unwrap();
    let q1 = d.lookup("Period", "Q1").unwrap();
    d.set_attribute(q1, "Days", Some(AttrValue::Number(90.0)), false).unwrap();
    d.add_hierarchy("Alt").unwrap();
    let d2 = DimensionBuilder::rebuilt(&d);
    assert_eq!(d2.lookup("Period", "Q1").unwrap(), q1);
    assert_eq!(d2.leaf_weights(q1).len(), 3);
    assert_eq!(d2.attribute_value("Days", q1), Some(&AttrValue::Number(90.0)));
    assert_eq!(d2.all_leaves_hierarchy_name(), "Leaves");
}
