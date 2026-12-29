use std::io::{Read, Write};
use std::path::PathBuf;

use clap::{Args, Subcommand};
use mr_core::notebook::{LlamaNotebook, NotebookRequest, NotebookWorkload, MAX_SCRIPT_BYTES};

use crate::output::CliError;

#[derive(Debug, Subcommand)]
pub enum NotebookCmd {
    #[command(about = "Write a Jupyter notebook to standard output.")]
    Create(CreateArgs),
}

#[derive(Debug, Args)]
pub struct CreateArgs {
    #[arg(
        long,
        required_unless_present = "script",
        conflicts_with = "script",
        help = "Public Hugging Face text-generation model in owner/repo form."
    )]
    model: Option<String>,
    #[arg(
        long,
        requires = "model",
        help = "Use llama.cpp and a Hugging Face GGUF repository."
    )]
    llama_cpp: bool,
    #[arg(
        long,
        requires = "llama_cpp",
        help = "GGUF weight quantization, for example Q4_K_M."
    )]
    quant: Option<String>,
    #[arg(
        long,
        requires = "llama_cpp",
        help = "Exact GGUF file path in the repository."
    )]
    gguf_file: Option<String>,
    #[arg(long, requires = "llama_cpp", help = "Model repository revision.")]
    revision: Option<String>,
    #[arg(
        long,
        requires = "llama_cpp",
        help = "Type of both KV caches, for example q8_0."
    )]
    cache_quant: Option<String>,
    #[arg(long, requires = "llama_cpp", help = "Context size in tokens.")]
    context: Option<u32>,
    #[arg(long, requires = "llama_cpp", help = "Maximum generated tokens.")]
    max_tokens: Option<u32>,
    #[arg(long, help = "File containing custom Python code.")]
    script: Option<PathBuf>,
    #[arg(long, help = "Preferred Colab GPU, for example T4.")]
    gpu: Option<String>,
}

pub fn run(NotebookCmd::Create(args): NotebookCmd) -> Result<(), CliError> {
    let workload = if let Some(model) = args.model {
        if args.llama_cpp {
            NotebookWorkload::LlamaCpp(LlamaNotebook {
                model,
                revision: args.revision,
                model_file: args.gguf_file,
                weight_quant: args.quant,
                cache_quant: args.cache_quant,
                context: args.context,
                max_tokens: args.max_tokens,
            })
        } else {
            NotebookWorkload::Inference { model }
        }
    } else {
        let path = args
            .script
            .ok_or_else(|| CliError::usage("Specify --model or --script"))?;
        let mut script = String::new();
        std::fs::File::open(&path)
            .and_then(|file| {
                file.take((MAX_SCRIPT_BYTES + 1) as u64)
                    .read_to_string(&mut script)
            })
            .map_err(|error| {
                CliError::failure(format!("Cannot read {}: {error}", path.display()))
            })?;
        NotebookWorkload::Custom { script }
    };
    let document = NotebookRequest {
        gpu: args.gpu,
        workload,
    }
    .build()
    .map_err(CliError::validation)?;
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, &document)
        .map_err(|e| CliError::failure(e.to_string()))?;
    writeln!(stdout).map_err(|e| CliError::failure(e.to_string()))
}
