use std::path::PathBuf;
use std::sync::Arc;

use futures::{StreamExt, TryStreamExt};
use reqwest::Client;
use tokio::fs::{File, OpenOptions};
use tokio::io::AsyncReadExt;
use tokio::io::AsyncSeekExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio_util::compat::FuturesAsyncReadCompatExt;

use async_compression::tokio::bufread::ZlibDecoder;

use crate::content_system::types::Endpoint;
use crate::content_system::types::{v1, v2};
use crate::errors::io_error;
use crate::errors::not_ready_error;
use crate::errors::request_error;
use crate::errors::zlib_error;
use crate::errors::EmptyResult;
use crate::utils::{assemble_url, try_hash_to_galaxy_path};

use super::progress::{load_chunk_state, write_chunk_state, WorkerUpdate};

const BUFFER_SIZE: usize = 256 * 1024;
const MAX_CHUNK_BYTES: usize = 64 * 1024 * 1024;

fn validate_chunk_sizes(
    size: i64,
    compressed_size: i64,
) -> Result<(usize, usize), crate::Error> {
    let size = usize::try_from(size).map_err(|_| not_ready_error("invalid chunk size"))?;
    if size > MAX_CHUNK_BYTES {
        return Err(not_ready_error("chunk size exceeds limit"));
    }
    let compressed_size = usize::try_from(compressed_size)
        .map_err(|_| not_ready_error("invalid compressed chunk size"))?;
    Ok((size, compressed_size))
}

fn v1_range(offset: i64, size: i64) -> Result<Option<(i64, i64, u64)>, crate::Error> {
    if offset < 0 || size < 0 {
        return Err(not_ready_error("invalid v1 file offset or size"));
    }
    if size == 0 {
        return Ok(None);
    }
    let end = offset
        .checked_add(size - 1)
        .ok_or_else(|| not_ready_error("v1 file range overflow"))?;
    Ok(Some((offset, end, size as u64)))
}

//TODO: handle downloads gracefully

pub async fn v1(
    _permit: OwnedSemaphorePermit,
    reqwest_client: Client,
    endpoints: Vec<Endpoint>,
    entry: v1::DepotEntry,
    destination_path: PathBuf,
    result_report: UnboundedSender<WorkerUpdate>,
) -> EmptyResult {
    let file = if let v1::DepotEntry::File(f) = entry {
        f
    } else {
        return Ok(());
    };
    let download_path = format!("{}.download", destination_path.to_str().unwrap());
    let Some(endpoint) = endpoints.first() else {
        return Err(not_ready_error("no endpoints for download"));
    };
    let url = assemble_url(endpoint, "main.bin");

    let Some(offset) = *file.offset() else {
        log::warn!("Offset was not set for v1 file, this shouldn't happen!");
        return Ok(());
    };
    let range = v1_range(offset, *file.size())?;

    let mut file_handle = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&download_path)
        .await
        .map_err(io_error)?;

    if let Some((start, end, expected_size)) = range {
        let response = reqwest_client
            .get(url)
            .header("Range", format!("bytes={}-{}", start, end))
            .send()
            .await
            .map_err(request_error)?;
        if response.status() != reqwest::StatusCode::PARTIAL_CONTENT {
            return Err(not_ready_error(
                "v1 download did not return partial content",
            ));
        }
        if response
            .content_length()
            .map_or(false, |len| len != expected_size)
        {
            return Err(not_ready_error("v1 download length mismatch"));
        }

        let mut written: u64 = 0;
        let mut stream = response.bytes_stream();
        while let Some(item) = stream.next().await {
            let chunk = item.map_err(io_error)?;
            written = written
                .checked_add(chunk.len() as u64)
                .ok_or_else(|| not_ready_error("v1 download size overflow"))?;
            if written > expected_size {
                return Err(not_ready_error("v1 download exceeds declared size"));
            }
            let _ = result_report.send(WorkerUpdate::Download(chunk.len()));
            file_handle.write_all(&chunk).await.map_err(io_error)?;
            let _ = result_report.send(WorkerUpdate::Write(chunk.len()));
        }
        if written != expected_size {
            return Err(not_ready_error("v1 download incomplete"));
        }
    }

    file_handle.flush().await.map_err(io_error)?;
    drop(file_handle);

    tokio::fs::rename(download_path, destination_path)
        .await
        .map_err(io_error)?;
    Ok(())
}

pub async fn v2(
    _permit: OwnedSemaphorePermit,
    reqwest_client: Client,
    chunk_semaphore: Arc<Semaphore>,
    endpoints: Vec<Endpoint>,
    entry: v2::DepotEntry,
    destination_path: PathBuf,
    result_report: UnboundedSender<WorkerUpdate>,
) -> EmptyResult {
    let chunks = match &entry {
        v2::DepotEntry::File(file) => file.chunks.clone(),
        v2::DepotEntry::Diff(diff) => diff.chunks.clone(),
        _ => return Ok(()),
    };

    let download_path = format!("{}.download", destination_path.to_str().unwrap());
    let state_path = format!("{}.state", destination_path.to_str().unwrap());

    let mut file_handle = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&download_path)
        .await
        .map_err(io_error)?;

    let mut state_file: Option<File> = if chunks.len() > 1 {
        let new_handle = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&state_path)
            .await
            .map_err(io_error)?;
        Some(new_handle)
    } else {
        None
    };

    let Some(endpoint) = endpoints.first() else {
        return Err(not_ready_error("no endpoints for download"));
    };
    let mut handles: Vec<_> = Vec::new();

    let mut state = load_chunk_state(&state_path).await.unwrap_or_default();
    state.header.number_of_chunks = chunks.len() as u32;
    state.chunks.resize(chunks.len(), false);

    let mut offset: i64 = 0;
    for (index, chunk) in chunks.into_iter().enumerate() {
        let reqwest_client = reqwest_client.clone();
        let chunk_semaphore = chunk_semaphore.clone();
        let (expected_size, compressed_size) =
            validate_chunk_sizes(*chunk.size(), *chunk.compressed_size())?;
        let chunk_offset = offset;
        offset = offset
            .checked_add(*chunk.size())
            .ok_or_else(|| not_ready_error("chunk offset overflow"))?;
        if *state.chunks.get(index).unwrap_or(&false) {
            continue;
        }
        let result_report = result_report.clone();
        let chunk_handle = async move {
            let _permit = chunk_semaphore
                .acquire()
                .await
                .map_err(|_| not_ready_error("chunk semaphore closed"))?;
            let galaxy_path = try_hash_to_galaxy_path(chunk.compressed_md5())?;
            let url = assemble_url(endpoint, &galaxy_path);

            tokio::spawn(async move {
                let response = reqwest_client
                    .get(url)
                    .send()
                    .await
                    .map_err(request_error)?;

                let chunk_data = response.bytes_stream();
                let chunk_data = chunk_data
                    .map_err(|e| futures::io::Error::new(futures::io::ErrorKind::Other, e))
                    .into_async_read();
                let reader = BufReader::with_capacity(BUFFER_SIZE, chunk_data.compat());
                let mut decompressed_data = ZlibDecoder::new(reader);
                let mut buffer = Vec::with_capacity(expected_size);
                (&mut decompressed_data)
                    .take(expected_size as u64 + 1)
                    .read_to_end(&mut buffer)
                    .await
                    .map_err(zlib_error)?;
                if buffer.len() != expected_size {
                    return Err(not_ready_error("decompressed chunk size mismatch"));
                }

                let _ =
                    result_report.send(WorkerUpdate::Download(compressed_size));
                Ok((buffer, index, chunk_offset))
            })
            .await
            .unwrap_or_else(|_| Err(not_ready_error("chunk download task failed")))
        };
        handles.push(chunk_handle)
    }

    let mut stream = futures::stream::iter(handles).buffer_unordered(6);

    while let Some(chunk) = stream.next().await {
        let (chunk, index, offset) = chunk?;
        let seek_offset =
            u64::try_from(offset).map_err(|_| not_ready_error("invalid chunk offset"))?;
        file_handle
            .seek(std::io::SeekFrom::Start(seek_offset))
            .await
            .map_err(io_error)?;
        file_handle.write_all(&chunk).await.map_err(io_error)?;
        let _ = result_report.send(WorkerUpdate::Write(chunk.len()));
        if let Some(done) = state.chunks.get_mut(index) {
            *done = true;
        }
        if let Some(state_file) = &mut state_file {
            write_chunk_state(state_file, &state)
                .await
                .map_err(io_error)?;
            state_file
                .seek(std::io::SeekFrom::Start(0))
                .await
                .map_err(io_error)?;
            state_file.flush().await.map_err(io_error)?;
        }
    }
    file_handle.flush().await.map_err(io_error)?;
    drop(file_handle);
    drop(state_file);

    tokio::fs::rename(download_path, destination_path)
        .await
        .map_err(io_error)?;
    let _ = tokio::fs::remove_file(state_path).await.map_err(io_error);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{v1_range, validate_chunk_sizes};

    #[test]
    fn chunk_sizes_validated() {
        assert_eq!(validate_chunk_sizes(1024, 512).unwrap(), (1024, 512));
        assert!(validate_chunk_sizes(-1, 512).is_err());
        assert!(validate_chunk_sizes(1024, -1).is_err());
        assert!(validate_chunk_sizes(i64::MAX, 512).is_err());
    }

    #[test]
    fn v1_ranges_validated() {
        assert_eq!(v1_range(10, 5).unwrap(), Some((10, 14, 5)));
        assert_eq!(v1_range(10, 0).unwrap(), None);
        assert!(v1_range(-1, 5).is_err());
        assert!(v1_range(10, -5).is_err());
        assert!(v1_range(i64::MAX, 2).is_err());
    }
}
