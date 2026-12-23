// SPDX-License-Identifier: Apache-2.0
use super::{
    blend, intersection, offset, spline, subset, surface_curve, sweep, Carrier, CurveCarrier,
    SurfaceCarrier,
};
use cadmpeg_core::decode::DecodeContext;
use cadmpeg_ir::report::loss::LossNote;
use std::collections::{HashMap, HashSet};
use std::hash::Hash;

/// An exact carrier or a derived intersection carrier.
#[derive(Debug)]
pub(super) enum IndexedCurve {
    Exact(CurveCarrier),
    Derived(intersection::IntersectionCarrier),
}

impl IndexedCurve {
    /// Returns the curve carrier for either provenance variant.
    pub(super) fn carrier(&self) -> &CurveCarrier {
        match self {
            Self::Exact(carrier) => carrier,
            Self::Derived(intersection) => &intersection.carrier,
        }
    }

    fn carrier_mut(&mut self) -> &mut CurveCarrier {
        match self {
            Self::Exact(carrier) => carrier,
            Self::Derived(intersection) => &mut intersection.carrier,
        }
    }

    /// The support-UV rows belong to the chart points of the curve and turn with them.
    fn reverse_support_uv(&mut self) {
        if let Self::Derived(intersection) = self {
            for row in intersection.support_data.support_uv.iter_mut().flatten() {
                row.reverse();
            }
        }
    }
}

#[derive(Default)]
pub(super) struct CarrierIndex {
    curves: HashMap<u16, IndexedCurve>,
    surfaces: HashMap<u16, SurfaceCarrier>,
    /// Swept/spun surface constructions, resolved to a patch at face binding.
    sweeps: HashMap<u16, sweep::SweepCarrier>,
    /// Constant-radius rolling-ball constructions, resolved at face binding.
    blends: HashMap<u16, blend::BlendCarrier>,
    /// Exact offset-surface constructions, resolved recursively at face binding.
    offsets: HashMap<u16, offset::OffsetCarrier>,
    /// Zero-offset surface pairs referenced by rolling-ball constructions.
    blend_support_pairs: HashMap<u16, blend::SupportPairCarrier>,
    /// Spline carriers whose pole and weight lanes do not pair, each a loss
    /// naming its attribute id and the pairing's own refusal.
    pub(super) lane_refusals: Vec<LossNote>,
    /// Carriers read with the wide-pointer framing: attribute, curve or surface, and whether a
    /// reference needs more than sixteen bits. Filled only when the scan is told to count.
    pub(super) wide_read: Vec<(u16, bool, bool)>,
}

impl CarrierIndex {
    pub(super) fn insert(
        &mut self,
        ctx: &DecodeContext<'_>,
        carrier: Carrier,
    ) -> Result<(), cadmpeg_core::CodecError> {
        match carrier {
            Carrier::Curve(carrier) => {
                ctx.admit_hash_map_entry(
                    &mut self.curves,
                    &carrier.attr,
                    "index SLDPRT curve carriers",
                )?;
                self.curves
                    .insert(carrier.attr, IndexedCurve::Exact(carrier));
            }
            Carrier::Surface(carrier) => {
                ctx.admit_hash_map_entry(
                    &mut self.surfaces,
                    &carrier.attr,
                    "index SLDPRT surface carriers",
                )?;
                self.surfaces.insert(carrier.attr, carrier);
            }
        }
        Ok(())
    }

    pub(super) fn curve(&self, attr: u16) -> Option<&IndexedCurve> {
        self.curves.get(&attr)
    }

    pub(super) fn surface_kind(&self, attr: u16) -> String {
        if let Some(c) = self.surfaces.get(&attr) {
            return format!("{:?}", c.geometry)
                .chars()
                .skip(7)
                .take(10)
                .collect();
        }
        if let Some(o) = self.offsets.get(&attr) {
            return format!(
                "offset({} {})",
                o.distance.get(),
                self.surface_kind(o.support)
            );
        }
        if self.blends.contains_key(&attr) {
            return "blend".into();
        }
        if self.sweeps.contains_key(&attr) {
            return "sweep".into();
        }
        "absent".into()
    }

    pub(super) fn curve_attrs(
        &self,
        ctx: &DecodeContext<'_>,
    ) -> Result<HashSet<u16>, cadmpeg_core::CodecError> {
        let mut attrs = HashSet::new();
        ctx.reserve_set(
            &mut attrs,
            self.curves.len(),
            "collect SLDPRT curve attributes",
        )?;
        attrs.extend(self.curves.keys().copied());
        Ok(attrs)
    }

    /// The sorted keys of the curve carriers and of the surface carriers of every kind.
    pub(super) fn sorted_keys(
        &self,
        ctx: &DecodeContext<'_>,
    ) -> Result<(Vec<u16>, Vec<u16>), cadmpeg_core::CodecError> {
        let mut curves: Vec<u16> = self.curves.keys().copied().collect();
        let mut surfaces: Vec<u16> = self
            .surfaces
            .keys()
            .chain(self.sweeps.keys())
            .chain(self.blends.keys())
            .chain(self.offsets.keys())
            .copied()
            .collect();
        ctx.sort_unstable_by(
            &mut curves,
            u16::cmp,
            |_| 0,
            "sort SLDPRT curve carrier keys",
        )?;
        ctx.sort_unstable_by(
            &mut surfaces,
            u16::cmp,
            |_| 0,
            "sort SLDPRT surface carrier keys",
        )?;
        surfaces.dedup();
        Ok((curves, surfaces))
    }

    /// Whether a curve carrier or a surface carrier of the family has this key.
    pub(super) fn has(&self, attr: u16, curve: bool) -> bool {
        if curve {
            self.curves.contains_key(&attr)
        } else {
            self.surfaces.contains_key(&attr)
        }
    }

    pub(super) fn surface(&self, attr: u16) -> Option<&SurfaceCarrier> {
        self.surfaces.get(&attr)
    }

    /// Swept/spun surface construction carried by one attribute.
    pub(super) fn sweep(&self, attr: u16) -> Option<&sweep::SweepCarrier> {
        self.sweeps.get(&attr)
    }

    /// Constant-radius rolling-ball construction carried by `attr`.
    pub(super) fn blend(&self, attr: u16) -> Option<&blend::BlendCarrier> {
        self.blends.get(&attr)
    }

    /// Exact offset-surface construction carried by `attr`.
    pub(super) fn offset(&self, attr: u16) -> Option<&offset::OffsetCarrier> {
        self.offsets.get(&attr)
    }

    /// Zero-offset surface pair carried by `attr`.
    pub(super) fn blend_support_pair(&self, attr: u16) -> Option<&blend::SupportPairCarrier> {
        self.blend_support_pairs.get(&attr)
    }

    pub(super) fn insert_intersection(
        &mut self,
        ctx: &DecodeContext<'_>,
        intersection: intersection::IntersectionCarrier,
    ) -> Result<(), cadmpeg_core::CodecError> {
        ctx.admit_hash_map_entry(
            &mut self.curves,
            &intersection.carrier.attr,
            "index SLDPRT intersection carriers",
        )?;
        self.curves
            .entry(intersection.carrier.attr)
            .or_insert(IndexedCurve::Derived(intersection));
        Ok(())
    }

    /// Index a curve unless its identity already has a carrier.
    fn insert_missing_curve(
        &mut self,
        ctx: &DecodeContext<'_>,
        curve: IndexedCurve,
    ) -> Result<(), cadmpeg_core::CodecError> {
        let attr = curve.carrier().attr;
        ctx.admit_hash_map_entry(
            &mut self.curves,
            &attr,
            "index SLDPRT surface curve carriers",
        )?;
        self.curves.entry(attr).or_insert(curve);
        Ok(())
    }

    #[cfg(test)]
    fn insert_blend_support_pair(&mut self, attr: u16, carrier: blend::SupportPairCarrier) {
        self.blend_support_pairs.insert(attr, carrier);
    }

    pub(super) fn merge_missing(
        &mut self,
        ctx: &DecodeContext<'_>,
        other: Self,
    ) -> Result<(), cadmpeg_core::CodecError> {
        merge_missing_map(
            ctx,
            &mut self.curves,
            other.curves,
            "merge SLDPRT curve carriers",
        )?;
        merge_missing_map(
            ctx,
            &mut self.surfaces,
            other.surfaces,
            "merge SLDPRT surface carriers",
        )?;
        merge_missing_map(
            ctx,
            &mut self.sweeps,
            other.sweeps,
            "merge SLDPRT sweep carriers",
        )?;
        merge_missing_map(
            ctx,
            &mut self.blends,
            other.blends,
            "merge SLDPRT blend carriers",
        )?;
        merge_missing_map(
            ctx,
            &mut self.offsets,
            other.offsets,
            "merge SLDPRT offset carriers",
        )?;
        merge_missing_map(
            ctx,
            &mut self.blend_support_pairs,
            other.blend_support_pairs,
            "merge SLDPRT blend support pairs",
        )?;
        ctx.reserve_capacity(
            &mut self.lane_refusals,
            other.lane_refusals.len(),
            "merge SLDPRT lane refusals",
        )?;
        self.lane_refusals.extend(other.lane_refusals);
        Ok(())
    }
}

impl CarrierIndex {
    /// Turn each curve toward its owning edge, as `markers` reads the stored
    /// orientation marker. Patching reads the stored form, so only a decode applies this.
    pub(super) fn into_edge_oriented(
        mut self,
        ctx: &DecodeContext<'_>,
        markers: super::CurveMarkers,
    ) -> Result<Self, cadmpeg_core::CodecError> {
        for curve in self.curves.values_mut() {
            if curve.carrier_mut().orient_to_edge(ctx, markers)? {
                curve.reverse_support_uv();
            }
        }
        Ok(self)
    }

    /// Reverse the parameter direction of one curve that its marker describes.
    ///
    /// The curve of a tolerant edge belongs to a coedge, and its marker describes the direction of
    /// that coedge. [`Self::into_edge_oriented`] applies the marker as for an edge, so the curve of
    /// a reversed coedge has to be turned once more.
    pub(super) fn turn_curve(
        &mut self,
        ctx: &DecodeContext<'_>,
        attr: u16,
    ) -> Result<(), cadmpeg_core::CodecError> {
        if let Some(curve) = self.curves.get_mut(&attr) {
            if curve.carrier().marker.is_some() && curve.carrier_mut().turn(ctx)? {
                curve.reverse_support_uv();
            }
        }
        Ok(())
    }
}

fn merge_missing_map<K: Eq + Hash, V>(
    ctx: &DecodeContext<'_>,
    target: &mut HashMap<K, V>,
    source: HashMap<K, V>,
    operation: &'static str,
) -> Result<(), cadmpeg_core::CodecError> {
    for (key, value) in source {
        if !target.contains_key(&key) {
            ctx.insert_hash_map(target, key, value, operation)?;
        }
    }
    Ok(())
}

/// Scan the whole stream body for compact analytic carriers, keyed by attribute
/// id. A later occurrence in one stream replaces an earlier occurrence at the
/// same identity. Cross-stream precedence is applied by [`CarrierIndex::merge_missing`]:
/// the partition carrier remains authoritative and a deltas carrier fills only
/// an absent identity.
pub(super) fn scan_carriers(
    ctx: &DecodeContext<'_>,
    body: &[u8],
    markers: super::CurveMarkers,
) -> Result<CarrierIndex, cadmpeg_core::CodecError> {
    scan_carriers_stored(ctx, body)?.into_edge_oriented(ctx, markers)
}

/// Scan the carriers with the stored parameter direction of every curve.
/// Patching rewrites stored values, so it reads the stored form.
pub(super) fn scan_carriers_stored(
    ctx: &DecodeContext<'_>,
    body: &[u8],
) -> Result<CarrierIndex, cadmpeg_core::CodecError> {
    scan_carriers_with(ctx, body, false)
}

/// [`scan_carriers`], reading the compact analytic, blend, offset, and intersection records that
/// carry wide pointers when `wide` is set.
pub(super) fn scan_carriers_with(
    ctx: &DecodeContext<'_>,
    body: &[u8],
    wide: bool,
) -> Result<CarrierIndex, cadmpeg_core::CodecError> {
    ctx.charge_work(
        cadmpeg_core::decode::u64_from_index(body.len()),
        "scan SLDPRT analytic carriers",
    )?;
    let mut out = CarrierIndex::default();
    let mut i = 0usize;
    while i + 2 <= body.len() {
        if body[i] == 0x00 {
            if let Some(count) = body
                .get(i + 1)
                .copied()
                .and_then(super::analytic_value_count)
            {
                ctx.charge_work(
                    cadmpeg_core::decode::u64_from_index(
                        (count * 8 + super::DELTAS_MARKER_OFFSET + 3) * 3,
                    ),
                    "probe SLDPRT analytic carrier",
                )?;
            }
            if let Some((c, framing)) = super::parse_carrier_framed(body, i, wide) {
                if framing != super::Framing::Strict {
                    let (attr, curve) = match &c {
                        Carrier::Curve(carrier) => (carrier.attr, true),
                        Carrier::Surface(carrier) => (carrier.attr, false),
                    };
                    ctx.push_vec(
                        &mut out.wide_read,
                        (attr, curve, framing == super::Framing::WideOver16),
                        "collect SLDPRT wide-pointer carriers",
                    )?;
                }
                out.insert(ctx, c)?;
            }
        }
        i += 1;
    }
    let mut lane_refusals = Vec::new();
    for carrier in spline::scan_curve_carriers(ctx, body, &mut lane_refusals)?.into_values() {
        out.insert(ctx, Carrier::Curve(carrier))?;
    }
    for carrier in spline::scan_surface_carriers(ctx, body, &mut lane_refusals)?.into_values() {
        out.insert(ctx, Carrier::Surface(carrier))?;
    }
    out.sweeps = sweep::scan_sweep_carriers(ctx, body)?;
    let blend::BlendCarriers { blends, pairs } = blend::scan(ctx, body, wide)?;
    out.blends = blends;
    out.blend_support_pairs = pairs;
    out.offsets = offset::scan(ctx, body, wide)?;
    for intersection in
        intersection::scan_intersection_carriers(ctx, body, wide, &mut lane_refusals)?.into_values()
    {
        out.insert_intersection(ctx, intersection)?;
    }
    for carrier in surface_curve::scan(ctx, body, &out)? {
        out.insert_missing_curve(ctx, IndexedCurve::Exact(carrier))?;
    }
    // A bounded curve can name an exact curve, a surface curve, or an intersection curve.
    for curve in subset::scan(ctx, body, &out)? {
        match curve {
            IndexedCurve::Exact(carrier) => out.insert(ctx, Carrier::Curve(carrier))?,
            IndexedCurve::Derived(intersection) => out.insert_intersection(ctx, intersection)?,
        }
    }
    out.lane_refusals = lane_refusals;
    Ok(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn analytic_carrier_scan_admits_work_before_empty_pass() {
        let arena = cadmpeg_core::decode::DecodeArena::new();
        let mut policy = cadmpeg_core::decode::DecodePolicy::service();
        policy.limits.max_work_units = 0;
        let body = [0xff; 4096];
        let (ctx, _) =
            cadmpeg_core::decode::DecodeContext::from_root_bytes(&body, &arena, &policy).unwrap();
        let (result, allocations) = crate::test_support::allocation::count_allocations(|| {
            super::scan_carriers(&ctx, &body, crate::brep::CurveMarkers::SolidWorks)
        });
        let Err(cadmpeg_core::CodecError::ResourceLimit(limit)) = result else {
            panic!("work refusal");
        };
        assert_eq!(limit.operation, "scan SLDPRT analytic carriers");
        assert_eq!(
            limit.dimension,
            cadmpeg_core::decode::ResourceDimension::WorkUnits
        );
        assert_eq!(ctx.resource_refusal(), Some(limit));
        assert_eq!(allocations, 0);
    }

    use super::{blend, CarrierIndex};

    fn blend_body() -> Vec<u8> {
        let mut bytes = vec![0x00, 0x38, 0xff];
        bytes.extend_from_slice(&9u16.to_be_bytes());
        bytes.extend_from_slice(&17u32.to_be_bytes());
        for reference in [1u16, 2, 3, 4, 1] {
            bytes.extend_from_slice(&reference.to_be_bytes());
        }
        bytes.push(0x2b);
        bytes.push(0x45);
        for reference in [11u16, 12, 13] {
            bytes.extend_from_slice(&reference.to_be_bytes());
        }
        for value in [-0.0005f64, -0.0005, 1.0, -1.0] {
            bytes.extend_from_slice(&value.to_be_bytes());
        }
        bytes
    }

    fn carrier_refusal(
        dimension: cadmpeg_core::decode::ResourceDimension,
        operation: &str,
    ) -> cadmpeg_core::decode::ResourceLimit {
        let bytes = blend_body();
        let mut policy = cadmpeg_core::decode::DecodePolicy::service();
        match dimension {
            cadmpeg_core::decode::ResourceDimension::CollectionItems => {
                policy.limits.max_collection_items = 0;
            }
            cadmpeg_core::decode::ResourceDimension::WorkUnits => {
                policy.limits.max_work_units = 0;
            }
            _ => panic!("carrier test selects a collection or work limit"),
        }
        for _ in 0..1024 {
            let arena = cadmpeg_core::decode::DecodeArena::new();
            let (ctx, _) =
                cadmpeg_core::decode::DecodeContext::from_root_bytes(&bytes, &arena, &policy)
                    .expect("test carrier bytes fit the root limit");
            let Err(cadmpeg_core::CodecError::ResourceLimit(limit)) =
                super::scan_carriers(&ctx, &bytes, crate::brep::CurveMarkers::SolidWorks)
            else {
                panic!("expected a carrier resource refusal");
            };
            assert_eq!(limit.dimension, dimension);
            if limit.operation == operation {
                let just_below = limit.used + limit.additional - 1;
                match dimension {
                    cadmpeg_core::decode::ResourceDimension::CollectionItems => {
                        policy.limits.max_collection_items = just_below;
                    }
                    cadmpeg_core::decode::ResourceDimension::WorkUnits => {
                        policy.limits.max_work_units = just_below;
                    }
                    _ => panic!("carrier test selects a collection or work limit"),
                }
                let arena = cadmpeg_core::decode::DecodeArena::new();
                let (ctx, _) =
                    cadmpeg_core::decode::DecodeContext::from_root_bytes(&bytes, &arena, &policy)
                        .expect("test carrier bytes fit the root limit");
                let Err(cadmpeg_core::CodecError::ResourceLimit(repeated)) =
                    super::scan_carriers(&ctx, &bytes, crate::brep::CurveMarkers::SolidWorks)
                else {
                    panic!("one unit below the carrier request must refuse");
                };
                assert_eq!(repeated.dimension, dimension);
                assert_eq!(repeated.operation, operation);
                return limit;
            }
            let next = limit.used + limit.additional;
            match dimension {
                cadmpeg_core::decode::ResourceDimension::CollectionItems => {
                    policy.limits.max_collection_items = next;
                }
                cadmpeg_core::decode::ResourceDimension::WorkUnits => {
                    policy.limits.max_work_units = next;
                }
                _ => panic!("carrier test selects a collection or work limit"),
            }
        }
        panic!("carrier charge was not reached");
    }

    #[test]
    fn carrier_scan_refuses_collection_limit() {
        let limit = carrier_refusal(
            cadmpeg_core::decode::ResourceDimension::CollectionItems,
            "index SLDPRT blend carriers",
        );
        assert_eq!(limit.additional, 1);
    }

    #[test]
    fn carrier_scan_refuses_work_limit() {
        let limit = carrier_refusal(
            cadmpeg_core::decode::ResourceDimension::WorkUnits,
            "scan SLDPRT blend carriers",
        );
        assert!(limit.additional > 0);
    }

    #[test]
    fn merge_retains_zero_offset_blend_support_pairs() {
        let mut base = CarrierIndex::default();
        let mut delta = CarrierIndex::default();
        delta.insert_blend_support_pair(
            9,
            blend::SupportPairCarrier {
                supports: [11, 12],
                intersection: 13,
            },
        );

        let arena = cadmpeg_core::decode::DecodeArena::new();
        let (ctx, _) = cadmpeg_core::decode::DecodeContext::from_root_bytes(
            &[],
            &arena,
            &cadmpeg_core::decode::DecodePolicy::service(),
        )
        .expect("test merge fits service policy");
        base.merge_missing(&ctx, delta)
            .expect("test merge fits service policy");

        let pair = base.blend_support_pair(9).expect("support pair");
        assert_eq!(pair.supports, [11, 12]);
        assert_eq!(pair.intersection, 13);
    }
}
