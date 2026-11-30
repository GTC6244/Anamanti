//! Export a trained classifier as an ONNX model the display's `tract` loads like any
//! openWakeWord classifier: input `[1, 16, 96]`, output `[1, 1]`.
//!
//! The graph uses only the ops the bundled `hey_jarvis.onnx` already uses
//! (Flatten, MatMul, Add, Sub, Mul, Div, Sqrt, ReduceMean, Relu, Sigmoid), with
//! LayerNorm written out as primitives at opset 13, so a device that runs the stock
//! model runs this one. [`self_test`] loads the bytes back through `tract` and
//! checks them against the Rust forward pass before a model is ever shipped.

use anyhow::{ensure, Context, Result};
use prost::Message;
use tract_onnx::pb;
use tract_onnx::prelude::*;

use super::features::{EMBED_DIM, WINDOW_EMBEDDINGS};
use super::train::{Mlp, LN_EPS};

const FLOAT: i32 = pb::tensor_proto::DataType::Float as i32;
const OPSET: i64 = 13;

/// Serialize `net` as ONNX. `doc` lands in the model's doc string (the phrase).
pub fn export(net: &Mlp, doc: &str) -> Vec<u8> {
    let mut g = Graph::default();
    let (layers, head_w, head_b) = net.tensors();

    g.node("Flatten", &["input"], "x0", vec![int_attr("axis", 1)]);
    g.constant("ln_eps", &[], &[LN_EPS]);
    let mut x = "x0".to_string();
    for (k, l) in layers.iter().enumerate() {
        let p = |s: &str| format!("l{k}_{s}");
        g.constant(&p("w"), &[l.inp as i64, l.out as i64], l.w);
        g.constant(&p("b"), &[l.out as i64], l.b);
        g.constant(&p("gamma"), &[l.out as i64], l.gamma);
        g.constant(&p("beta"), &[l.out as i64], l.beta);
        g.node("MatMul", &[&x, &p("w")], &p("mm"), vec![]);
        g.node("Add", &[&p("mm"), &p("b")], &p("z"), vec![]);
        // LayerNorm over the last axis, written out.
        let axes = || vec![ints_attr("axes", &[-1]), int_attr("keepdims", 1)];
        g.node("ReduceMean", &[&p("z")], &p("mean"), axes());
        g.node("Sub", &[&p("z"), &p("mean")], &p("d"), vec![]);
        g.node("Mul", &[&p("d"), &p("d")], &p("sq"), vec![]);
        g.node("ReduceMean", &[&p("sq")], &p("var"), axes());
        g.node("Add", &[&p("var"), "ln_eps"], &p("var_eps"), vec![]);
        g.node("Sqrt", &[&p("var_eps")], &p("std"), vec![]);
        g.node("Div", &[&p("d"), &p("std")], &p("norm"), vec![]);
        g.node("Mul", &[&p("norm"), &p("gamma")], &p("scaled"), vec![]);
        g.node("Add", &[&p("scaled"), &p("beta")], &p("y"), vec![]);
        g.node("Relu", &[&p("y")], &p("a"), vec![]);
        x = p("a");
    }
    g.constant("head_w", &[net.dims.hidden as i64, 1], head_w);
    g.constant("head_b", &[1], &[head_b]);
    g.node("MatMul", &[&x, "head_w"], "head_mm", vec![]);
    g.node("Add", &["head_mm", "head_b"], "logit", vec![]);
    g.node("Sigmoid", &["logit"], "output", vec![]);

    let graph = pb::GraphProto {
        name: "anamanti_wakeword".into(),
        node: g.nodes,
        initializer: g.inits,
        input: vec![value_info(
            "input",
            &[1, WINDOW_EMBEDDINGS as i64, EMBED_DIM as i64],
        )],
        output: vec![value_info("output", &[1, 1])],
        ..Default::default()
    };
    pb::ModelProto {
        ir_version: 7,
        opset_import: vec![pb::OperatorSetIdProto {
            domain: String::new(),
            version: OPSET,
        }],
        producer_name: "anamanti-core".into(),
        producer_version: env!("CARGO_PKG_VERSION").into(),
        doc_string: doc.into(),
        graph: Some(graph),
        ..Default::default()
    }
    .encode_to_vec()
}

/// Load `bytes` through `tract` as the display does and compare its scores with
/// `net`'s on `windows` (flattened `[16·96]` each). Returns the largest difference.
pub fn self_test(bytes: &[u8], net: &Mlp, windows: &[Vec<f32>]) -> Result<f32> {
    let model = tract_onnx::onnx()
        .model_for_read(&mut std::io::Cursor::new(bytes))
        .context("exported classifier does not parse")?
        .with_input_fact(
            0,
            InferenceFact::dt_shape(f32::datum_type(), vec![1, WINDOW_EMBEDDINGS, EMBED_DIM]),
        )?
        .into_optimized()?
        .into_runnable()?;
    let mut worst = 0f32;
    for w in windows {
        ensure!(
            w.len() == net.dims.input,
            "self-test window has the wrong size"
        );
        let input =
            tract_ndarray::Array3::from_shape_vec((1, WINDOW_EMBEDDINGS, EMBED_DIM), w.clone())?;
        let out = model.run(tvec!(input.into_tensor().into()))?;
        let got = out[0]
            .to_array_view::<f32>()?
            .iter()
            .copied()
            .fold(f32::MIN, f32::max);
        worst = worst.max((got - net.score(w)).abs());
    }
    Ok(worst)
}

#[derive(Default)]
struct Graph {
    nodes: Vec<pb::NodeProto>,
    inits: Vec<pb::TensorProto>,
}

impl Graph {
    fn node(
        &mut self,
        op: &str,
        inputs: &[&str],
        output: &str,
        attribute: Vec<pb::AttributeProto>,
    ) {
        self.nodes.push(pb::NodeProto {
            name: format!("{op}_{}", self.nodes.len()),
            op_type: op.into(),
            input: inputs.iter().map(|s| s.to_string()).collect(),
            output: vec![output.into()],
            attribute,
            ..Default::default()
        });
    }

    fn constant(&mut self, name: &str, dims: &[i64], values: &[f32]) {
        self.inits.push(pb::TensorProto {
            name: name.into(),
            dims: dims.to_vec(),
            data_type: FLOAT,
            raw_data: values.iter().flat_map(|v| v.to_le_bytes()).collect(),
            ..Default::default()
        });
    }
}

fn int_attr(name: &str, v: i64) -> pb::AttributeProto {
    pb::AttributeProto {
        name: name.into(),
        r#type: pb::attribute_proto::AttributeType::Int as i32,
        i: v,
        ..Default::default()
    }
}

fn ints_attr(name: &str, v: &[i64]) -> pb::AttributeProto {
    pb::AttributeProto {
        name: name.into(),
        r#type: pb::attribute_proto::AttributeType::Ints as i32,
        ints: v.to_vec(),
        ..Default::default()
    }
}

fn value_info(name: &str, dims: &[i64]) -> pb::ValueInfoProto {
    use pb::tensor_shape_proto::{dimension::Value, Dimension};
    pb::ValueInfoProto {
        name: name.into(),
        r#type: Some(pb::TypeProto {
            value: Some(pb::type_proto::Value::TensorType(pb::type_proto::Tensor {
                elem_type: FLOAT,
                shape: Some(pb::TensorShapeProto {
                    dim: dims
                        .iter()
                        .map(|&d| Dimension {
                            value: Some(Value::DimValue(d)),
                            ..Default::default()
                        })
                        .collect(),
                }),
            })),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wakeword::features::WINDOW_LEN;
    use crate::wakeword::train::Dims;
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    fn random_windows(rng: &mut StdRng, n: usize) -> Vec<Vec<f32>> {
        (0..n)
            .map(|_| {
                (0..WINDOW_LEN)
                    .map(|_| rng.gen_range(-20.0..20.0))
                    .collect()
            })
            .collect()
    }

    #[test]
    fn exported_model_scores_like_the_rust_network() {
        let mut rng = StdRng::seed_from_u64(11);
        for blocks in [0, 1, 2] {
            let net = Mlp::new(
                Dims {
                    blocks,
                    ..Dims::DEFAULT
                },
                &mut rng,
            );
            let bytes = export(&net, "okay brutus");
            let worst = self_test(&bytes, &net, &random_windows(&mut rng, 32)).unwrap();
            assert!(worst < 1e-4, "blocks={blocks}: tract differs by {worst}");
        }
    }

    #[test]
    fn exported_model_is_small() {
        let net = Mlp::new(Dims::DEFAULT, &mut StdRng::seed_from_u64(1));
        let bytes = export(&net, "");
        // ~50k f32 parameters plus a little graph.
        assert!(bytes.len() < 210_000, "{} bytes", bytes.len());
    }

    /// The fixture the display crate loads with its own (newer) tract, proving a
    /// Core-exported classifier runs on the device. Rewrite with
    /// `WRITE_WAKEWORD_FIXTURE=1`.
    #[test]
    fn display_fixture_matches_the_exporter() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/wakeword");
        let mut rng = StdRng::seed_from_u64(2026);
        let net = Mlp::new(Dims::DEFAULT, &mut rng);
        let windows = random_windows(&mut rng, 4);
        let scores: Vec<f32> = windows.iter().map(|w| net.score(w)).collect();
        let bytes = export(&net, "fixture");
        if std::env::var("WRITE_WAKEWORD_FIXTURE").is_ok() {
            std::fs::write(dir.join("tiny_ww.onnx"), &bytes).unwrap();
            std::fs::write(
                dir.join("tiny_ww_cases.json"),
                serde_json::to_string(&serde_json::json!({"windows": windows, "scores": scores}))
                    .unwrap(),
            )
            .unwrap();
        }
        let on_disk = std::fs::read(dir.join("tiny_ww.onnx")).unwrap();
        assert_eq!(
            on_disk, bytes,
            "exporter output changed; rewrite the fixture"
        );
    }
}
