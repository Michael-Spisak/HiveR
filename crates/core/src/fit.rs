//! Model fit estimate: will this model run on this node? Pure function, no I/O.
//! All sizes are MiB (1024 * 1024 bytes). Every component is rounded UP, so the estimate leans safe.
//! It is an estimate. `docs/ai-fit-measurements.md` records how far it was off on real models.

const MIB: f64 = 1_048_576.0;
/// Room kept free for the OS and other processes.
pub const MARGIN_MB: i64 = 1024;
/// VRAM kept free for the driver and display.
pub const VRAM_RESERVE_MB: i64 = 256;
/// Disk kept free after a download.
pub const DISK_RESERVE_MB: i64 = 5120;

#[derive(Debug, Clone, Copy)]
pub struct ModelSpec {
    pub size_bytes: u64,
    pub n_layers: u32,
    pub kv_bytes_per_token: u64,
    pub compute_buffer_mb: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct NodeCaps {
    pub ram_free_mb: i64,
    /// `None`: no usable GPU.
    pub vram_free_mb: Option<i64>,
    pub disk_free_mb: i64,
    /// Memory limits of running jobs and reserved worker slots.
    pub reserved_workers_mb: i64,
    /// RAM the other loaded models on this node need.
    pub other_models_mb: i64,
    /// Model file already on disk: no download, no disk check.
    pub file_present: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Fits,
    Partial,
    No,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Fit {
    pub verdict: Verdict,
    pub gpu_layers: u32,
    pub n_layers: u32,
    /// Weights that stay in RAM.
    pub model_mb: i64,
    pub kv_cache_mb: i64,
    pub compute_buffer_mb: i64,
    pub margin_mb: i64,
    /// Sum of the four above: RAM this model needs.
    pub ram_needed_mb: i64,
    /// RAM left after workers and other models.
    pub ram_available_mb: i64,
    pub missing_mb: i64,
    pub disk_needed_mb: i64,
    pub disk_ok: bool,
}

fn ceil_mb(x: f64) -> i64 {
    x.ceil() as i64
}

pub fn estimate(m: &ModelSpec, ctx: u32, n: &NodeCaps) -> Fit {
    let size_mb = m.size_bytes as f64 / MIB;
    let layers = m.n_layers.max(1);
    let layer_mb = size_mb / f64::from(layers);

    let gpu_layers = match n.vram_free_mb {
        Some(v) => ((v - VRAM_RESERVE_MB).max(0) as f64 / layer_mb)
            .floor()
            .min(f64::from(layers)) as u32,
        None => 0,
    };
    let cpu_part = size_mb - f64::from(gpu_layers) * layer_mb;
    let kv = m.kv_bytes_per_token as f64 * f64::from(ctx) / MIB;

    let (model_mb, kv_cache_mb) = (ceil_mb(cpu_part), ceil_mb(kv));
    let compute_buffer_mb = i64::from(m.compute_buffer_mb);
    let ram_needed_mb = model_mb + kv_cache_mb + compute_buffer_mb + MARGIN_MB;
    let ram_available_mb = n.ram_free_mb - n.reserved_workers_mb - n.other_models_mb;
    let missing_mb = (ram_needed_mb - ram_available_mb).max(0);

    let disk_needed_mb = if n.file_present { 0 } else { ceil_mb(size_mb) };
    let disk_ok = n.file_present || disk_needed_mb <= n.disk_free_mb - DISK_RESERVE_MB;

    let verdict = if missing_mb > 0 || !disk_ok {
        Verdict::No
    } else if n.vram_free_mb.is_some() && gpu_layers < layers {
        Verdict::Partial
    } else {
        Verdict::Fits
    };
    Fit {
        verdict,
        gpu_layers,
        n_layers: layers,
        model_mb,
        kv_cache_mb,
        compute_buffer_mb,
        margin_mb: MARGIN_MB,
        ram_needed_mb,
        ram_available_mb,
        missing_mb,
        disk_needed_mb,
        disk_ok,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1100 MiB, 28 layers (39.2857 MiB each), KV 112 KiB per token (448 MiB at 4096), 512 MiB compute buffer.
    const M: ModelSpec = ModelSpec {
        size_bytes: 1100 * 1_048_576,
        n_layers: 28,
        kv_bytes_per_token: 114_688,
        compute_buffer_mb: 512,
    };

    fn node() -> NodeCaps {
        NodeCaps {
            ram_free_mb: 9000,
            vram_free_mb: None,
            disk_free_mb: 80_000,
            reserved_workers_mb: 1024,
            other_models_mb: 0,
            file_present: false,
        }
    }

    // Hand-computed table. RAM needed = cpu_part + 448 + 512 + 1024.

    #[test]
    fn case1_all_layers_on_gpu_fits() {
        // vram 4096: (4096-256)/39.2857 = 97 -> all 28 layers. cpu_part 0. needed 1984. available 9000-1024 = 7976.
        let f = estimate(
            &M,
            4096,
            &NodeCaps {
                vram_free_mb: Some(4096),
                ..node()
            },
        );
        assert_eq!(
            (
                f.verdict,
                f.gpu_layers,
                f.model_mb,
                f.ram_needed_mb,
                f.ram_available_mb,
                f.missing_mb
            ),
            (Verdict::Fits, 28, 0, 1984, 7976, 0)
        );
    }

    #[test]
    fn case2_some_layers_on_gpu_is_partial() {
        // vram 1000: (1000-256)/39.2857 = 18.9 -> 18 layers. cpu_part = 1100 - 18*39.2857 = 392.857 -> 393. needed 393+448+512+1024 = 2377.
        let f = estimate(
            &M,
            4096,
            &NodeCaps {
                vram_free_mb: Some(1000),
                ..node()
            },
        );
        assert_eq!(
            (f.verdict, f.gpu_layers, f.model_mb, f.ram_needed_mb),
            (Verdict::Partial, 18, 393, 2377)
        );
    }

    #[test]
    fn case3_not_enough_ram_is_no() {
        // CPU only. needed 1100+448+512+1024 = 3084. available 2500-1024 = 1476. missing 1608.
        let f = estimate(
            &M,
            4096,
            &NodeCaps {
                ram_free_mb: 2500,
                ..node()
            },
        );
        assert_eq!(
            (f.verdict, f.ram_needed_mb, f.ram_available_mb, f.missing_mb),
            (Verdict::No, 3084, 1476, 1608)
        );
    }

    #[test]
    fn case4_disk_too_small_is_no_unless_file_exists() {
        // disk 5500 - reserve 5120 = 380 < 1100.
        let f = estimate(
            &M,
            4096,
            &NodeCaps {
                disk_free_mb: 5500,
                ..node()
            },
        );
        assert_eq!(
            (f.verdict, f.disk_ok, f.disk_needed_mb, f.missing_mb),
            (Verdict::No, false, 1100, 0)
        );
        let present = estimate(
            &M,
            4096,
            &NodeCaps {
                disk_free_mb: 5500,
                file_present: true,
                ..node()
            },
        );
        assert_eq!(
            (present.verdict, present.disk_ok, present.disk_needed_mb),
            (Verdict::Fits, true, 0)
        );
    }

    #[test]
    fn case5_cpu_only_node_that_has_room_fits() {
        // needed 3084 <= available 7976. No GPU, so CPU is the baseline: Fits, not Partial.
        let f = estimate(&M, 4096, &node());
        assert_eq!(
            (f.verdict, f.gpu_layers, f.ram_needed_mb, f.ram_available_mb),
            (Verdict::Fits, 0, 3084, 7976)
        );
    }

    #[test]
    fn case6_another_model_already_loaded_tips_it_over() {
        // other model needs 5000. available 9000-1024-5000 = 2976 < 3084. missing 108.
        let f = estimate(
            &M,
            4096,
            &NodeCaps {
                other_models_mb: 5000,
                ..node()
            },
        );
        assert_eq!(
            (f.verdict, f.ram_available_mb, f.missing_mb),
            (Verdict::No, 2976, 108)
        );
        // Same node with 4800 loaded: available 3176 >= 3084. Fits by 92 MiB.
        let ok = estimate(
            &M,
            4096,
            &NodeCaps {
                other_models_mb: 4800,
                ..node()
            },
        );
        assert_eq!(
            (ok.verdict, ok.ram_available_mb, ok.missing_mb),
            (Verdict::Fits, 3176, 0)
        );
    }

    #[test]
    fn case7_gpu_with_no_room_for_a_layer_is_partial_with_zero_layers() {
        // vram 200 < reserve 256 -> 0 layers. A GPU exists, so the verdict is Partial.
        let f = estimate(
            &M,
            4096,
            &NodeCaps {
                vram_free_mb: Some(200),
                ..node()
            },
        );
        assert_eq!(
            (f.verdict, f.gpu_layers, f.model_mb),
            (Verdict::Partial, 0, 1100)
        );
    }

    #[test]
    fn case8_longer_context_costs_more_kv() {
        // ctx 8192 doubles KV to 896. needed 1100+896+512+1024 = 3532.
        let f = estimate(&M, 8192, &node());
        assert_eq!((f.kv_cache_mb, f.ram_needed_mb), (896, 3532));
    }

    #[test]
    fn exact_boundary_fits_and_one_less_does_not() {
        let need = 3084 + 1024; // needed + workers
        assert_eq!(
            estimate(
                &M,
                4096,
                &NodeCaps {
                    ram_free_mb: need,
                    ..node()
                }
            )
            .verdict,
            Verdict::Fits
        );
        assert_eq!(
            estimate(
                &M,
                4096,
                &NodeCaps {
                    ram_free_mb: need - 1,
                    ..node()
                }
            )
            .verdict,
            Verdict::No
        );
    }

    #[test]
    fn zero_layers_in_spec_does_not_divide_by_zero() {
        let f = estimate(
            &ModelSpec { n_layers: 0, ..M },
            4096,
            &NodeCaps {
                vram_free_mb: Some(8000),
                ..node()
            },
        );
        assert_eq!(f.n_layers, 1);
    }
}
