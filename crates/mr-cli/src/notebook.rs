use std::io::{Read, Write};
use std::path::PathBuf;

use clap::{Args, Subcommand};
use mr_core::notebook::{LlamaNotebook, NotebookRequest, NotebookWorkload, MAX_SCRIPT_BYTES};

use crate::output::CliError;

#[derive(Debug, Subcommand)]
pub enum NotebookCmd {
    /// Write a Jupyter notebook to standard output.
    Create(CreateArgs),
}

#[derive(Debug, Args)]
pub struct CreateArgs {
    /// Public Hugging Face text-generation model in owner/repo form.
    #[arg(long, required_unless_present = "script", conflicts_with = "script")]
    model: Option<String>,
    /// Use llama.cpp and a Hugging Face GGUF repository.
    #[arg(long, requires = "model")]
    llama_cpp: bool,
    /// GGUF weight quantization, for example Q4_K_M.
    #[arg(long, requires = "llama_cpp")]
    quant: Option<String>,
    /// Exact GGUF file path in the repository.
    #[arg(long, requires = "llama_cpp")]
    gguf_file: Option<String>,
    /// Model repository revision.
    #[arg(long, requires = "llama_cpp")]
    revision: Option<String>,
    /// Type of both KV caches, for example q8_0.
    #[arg(long, requires = "llama_cpp")]
    cache_quant: Option<String>,
    /// Context size in tokens.
    #[arg(long, requires = "llama_cpp")]
    context: Option<u32>,
    /// Maximum generated tokens.
    #[arg(long, requires = "llama_cpp")]
    max_tokens: Option<u32>,
    /// File containing custom Python code.
    #[arg(long)]
    script: Option<PathBuf>,
    /// Preferred Colab GPU, for example T4.
    #[arg(long)]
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
