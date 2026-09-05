use std::fs::File;
use std::io::{BufRead, BufWriter, Write, stdout};

use anyhow::{Result, bail};

use hdr10plus::metadata::Hdr10PlusMetadata;
use hdr10plus::metadata_json::generate_json;

use super::{CliOptions, ExtractArgs, input_from_either};
use crate::core::ParserError;
use crate::core::av1_parser::{
    BitstreamCodec, OBU_METADATA, OBU_TEMPORAL_DELIMITER, Obu, extract_hdr10plus_t35_bytes,
    open_input, read_ivf_frame_header, read_obus_from_ivf_frame, try_read_ivf_file_header,
};
use crate::core::initialize_progress_bar;
use hevc_parser::io::IoFormat;
use crate::core::parser::{Parser, ParserOptions, TOOL_NAME, TOOL_VERSION};

pub struct Extractor {}

impl Extractor {
    pub fn extract_json(args: ExtractArgs, mut options: CliOptions) -> Result<()> {
        let ExtractArgs {
            input,
            input_pos,
            output,
            skip_reorder,
            limit,
        } = args;
        let input = input_from_either("extract", input, input_pos)?;

        let (codec, mut reader) = open_input(&input)?;

        if let BitstreamCodec::Av1 = codec {
            return Self::extract_json_av1(&mut reader, output, options, limit);
        }

        let format = hevc_parser::io::format_from_path(&input)?;

        if !options.verify && output.is_none() {
            options.verify = true
        };

        let pb = initialize_progress_bar(&format, &input)?;
        let mut parser = Parser::new(
            input,
            output,
            options,
            pb,
            skip_reorder,
            ParserOptions { limit },
        );

        match format {
            // The container processor needs to seek, so it reopens the file
            IoFormat::Matroska => parser.process_input(&format),
            _ => parser.process_reader(&format, &mut reader),
        }
    }

    fn extract_json_av1(
        reader: &mut dyn BufRead,
        output: Option<std::path::PathBuf>,
        options: CliOptions,
        limit: Option<u64>,
    ) -> Result<()> {
        // Sized handle over the trait object, so the generic readers accept it
        let mut reader = reader;

        let mut t35_frames: Vec<Vec<u8>> = Vec::new();
        let mut tu_count = 0u64;

        let mut collect = |obus: &[Obu]| {
            for obu in obus {
                if obu.obu_type == OBU_METADATA {
                    if let Some(t35) = extract_hdr10plus_t35_bytes(&obu.payload, options.validate) {
                        t35_frames.push(t35);
                    }
                }
            }
        };

        if try_read_ivf_file_header(&mut reader)?.is_some() {
            // IVF container: one temporal unit per IVF frame
            while let Some(fh) = read_ivf_frame_header(&mut reader)? {
                if limit.is_some_and(|l| tu_count >= l) {
                    break;
                }

                let mut frame_data = vec![0u8; fh.frame_size as usize];
                reader.read_exact(&mut frame_data)?;

                collect(&read_obus_from_ivf_frame(frame_data)?);

                tu_count += 1;
            }
        } else {
            // Raw AV1 bitstream: temporal units are delimited by OBU_TEMPORAL_DELIMITER
            let mut tu: Vec<Obu> = Vec::new();

            loop {
                let obu = Obu::read_from(&mut reader)?;
                let starts_new_tu = obu
                    .as_ref()
                    .is_some_and(|o| o.obu_type == OBU_TEMPORAL_DELIMITER);

                if (obu.is_none() || starts_new_tu) && !tu.is_empty() {
                    collect(&tu);
                    tu.clear();

                    tu_count += 1;

                    if limit.is_some_and(|l| tu_count >= l) {
                        break;
                    }
                }

                match obu {
                    None => break,
                    Some(obu) => tu.push(obu),
                }
            }
        }

        if t35_frames.is_empty() {
            bail!(ParserError::NoMetadataFound);
        }

        if options.verify {
            bail!(ParserError::MetadataDetected);
        }

        print!("Reading parsed dynamic metadata... ");
        stdout().flush().ok();

        let mut complete_metadata: Vec<Hdr10PlusMetadata> = Vec::new();
        for t35_bytes in &t35_frames {
            let meta = Hdr10PlusMetadata::parse(t35_bytes)?;
            if options.validate {
                meta.validate()?;
            }
            complete_metadata.push(meta);
        }

        println!("Done.");

        match output {
            Some(path) => {
                let save_file = File::create(&path).expect("Can't create file");
                let mut writer = BufWriter::with_capacity(10_000_000, save_file);

                print!("Generating and writing metadata to JSON file... ");
                stdout().flush().ok();

                let list: Vec<&Hdr10PlusMetadata> = complete_metadata.iter().collect();
                let final_json = generate_json(&list, TOOL_NAME, TOOL_VERSION);

                writeln!(writer, "{}", serde_json::to_string_pretty(&final_json)?)?;
                writer.flush()?;

                println!("Done.");
            }
            None => bail!("Output path required for AV1 extraction"),
        }

        Ok(())
    }
}
