use super::FgVertex;
use super::ImageGeometry;
use super::ImageVertex;
use super::geometry::PageGeometry;
use super::geometry::PaintLayer;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PageDrawRange {
    pub(super) page_index: usize,
    pub(super) index_start: u32,
    pub(super) index_count: u32,
}

#[derive(Default)]
pub(super) struct UploadBuffer {
    pub(super) buffer: Option<wgpu::Buffer>,
    pub(super) capacity: u64,
}

impl UploadBuffer {
    pub(super) fn write<T: bytemuck::Pod>(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        label: &'static str,
        usage: wgpu::BufferUsages,
        data: &[T],
    ) -> bool {
        let bytes = bytemuck::cast_slice(data);
        if bytes.is_empty() {
            return false;
        }

        let needed = bytes.len() as u64;
        if self.capacity < needed {
            self.capacity = next_upload_buffer_size(needed);
            self.buffer = Some(device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: self.capacity,
                usage: usage | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
        }

        if let Some(buffer) = &self.buffer {
            queue.write_buffer(buffer, 0, bytes);
            true
        } else {
            false
        }
    }

    pub(super) fn buffer(&self) -> Option<&wgpu::Buffer> {
        self.buffer.as_ref()
    }
}

pub(super) fn next_upload_buffer_size(needed: u64) -> u64 {
    needed.next_power_of_two().max(4096)
}

#[derive(Default)]
pub(super) struct GeometryUpload {
    pub(super) vertex_buffer: UploadBuffer,
    pub(super) index_buffer: UploadBuffer,
    pub(super) has_indices: bool,
    pub(super) index_count: u32,
}

impl GeometryUpload {
    pub(super) fn upload<V: bytemuck::Pod>(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        vertex_label: &'static str,
        index_label: &'static str,
        vertices: &[V],
        indices: &[u32],
    ) {
        self.vertex_buffer.write(
            device,
            queue,
            vertex_label,
            wgpu::BufferUsages::VERTEX,
            vertices,
        );
        self.has_indices = self.index_buffer.write(
            device,
            queue,
            index_label,
            wgpu::BufferUsages::INDEX,
            indices,
        );
        self.index_count = indices.len() as u32;
    }
}

pub(super) struct PageGeometryUpload<V> {
    pub(super) vertices: Vec<V>,
    pub(super) indices: Vec<u32>,
    pub(super) ranges: Vec<PageDrawRange>,
    pub(super) vertex_buffer: UploadBuffer,
    pub(super) index_buffer: UploadBuffer,
    pub(super) has_vertices: bool,
    pub(super) has_indices: bool,
}

impl<V> Default for PageGeometryUpload<V> {
    fn default() -> Self {
        Self {
            vertices: Vec::new(),
            indices: Vec::new(),
            ranges: Vec::new(),
            vertex_buffer: UploadBuffer::default(),
            index_buffer: UploadBuffer::default(),
            has_vertices: false,
            has_indices: false,
        }
    }
}

impl<V: bytemuck::Pod + Copy> PageGeometryUpload<V> {
    fn prepare_batches(
        &mut self,
        geometry: &PageGeometry<V>,
    ) {
        self.vertices.clear();
        self.indices.clear();
        self.ranges.clear();
        self.has_vertices = false;
        self.has_indices = false;
        for batch in &geometry.batches {
            self.push_batch(batch.page_index, &batch.vertices, &batch.indices);
        }
    }

    fn push_batch(
        &mut self,
        page_index: usize,
        vertices: &[V],
        indices: &[u32],
    ) {
        if indices.is_empty() {
            return;
        }

        let vertex_base = self.vertices.len() as u32;
        let index_start = self.indices.len() as u32;
        self.vertices.extend_from_slice(vertices);
        self.indices
            .extend(indices.iter().map(|index| index + vertex_base));
        self.ranges.push(PageDrawRange {
            page_index,
            index_start,
            index_count: indices.len() as u32,
        });
    }

    pub(super) fn upload(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        vertex_label: &'static str,
        index_label: &'static str,
    ) {
        self.has_vertices = self.vertex_buffer.write(
            device,
            queue,
            vertex_label,
            wgpu::BufferUsages::VERTEX,
            &self.vertices,
        );
        self.has_indices = self.index_buffer.write(
            device,
            queue,
            index_label,
            wgpu::BufferUsages::INDEX,
            &self.indices,
        );
    }

    pub(super) fn is_drawable(&self) -> bool {
        self.has_vertices && self.has_indices && !self.ranges.is_empty()
    }
}

pub(super) fn upload_image_geometry(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    upload: &mut PageGeometryUpload<ImageVertex>,
    geometry: &ImageGeometry,
) {
    upload_page_geometry(device, queue, upload, geometry, "img_verts", "img_idx");
}

fn upload_page_geometry<V: bytemuck::Pod>(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    upload: &mut PageGeometryUpload<V>,
    geometry: &PageGeometry<V>,
    vertex_label: &'static str,
    index_label: &'static str,
) {
    upload.prepare_batches(geometry);
    upload.upload(device, queue, vertex_label, index_label);
}

#[derive(Default)]
pub(super) struct PaintLayerUpload {
    pub(super) bg: GeometryUpload,
    pub(super) fg: PageGeometryUpload<FgVertex>,
}

impl PaintLayerUpload {
    pub(super) fn upload(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layer: &PaintLayer,
        (bg_vertices, bg_indices): (&'static str, &'static str),
    ) {
        self.bg.upload(
            device,
            queue,
            bg_vertices,
            bg_indices,
            &layer.bg.vertices,
            &layer.bg.indices,
        );
        upload_page_geometry(device, queue, &mut self.fg, &layer.fg, "fg_verts", "fg_idx");
    }
}

#[derive(Default)]
pub(super) struct RendererUploads {
    pub(super) surface_clear: GeometryUpload,
    pub(super) terminal_clear: GeometryUpload,
    pub(super) terminal_decorations: GeometryUpload,
    pub(super) terminal_cursor: GeometryUpload,
    pub(super) chrome: PaintLayerUpload,
    pub(super) terminal: PaintLayerUpload,
    pub(super) terminal_overlay: PaintLayerUpload,
    pub(super) overlay: PaintLayerUpload,
    pub(super) top_overlay: PaintLayerUpload,
    pub(super) toast: PaintLayerUpload,
    pub(super) dialog: PaintLayerUpload,
    pub(super) under_image: PageGeometryUpload<ImageVertex>,
    pub(super) middle_image: PageGeometryUpload<ImageVertex>,
    pub(super) over_image: PageGeometryUpload<ImageVertex>,
}

#[cfg(test)]
mod tests {
    use super::super::ClipRect;
    use super::super::FgGeometry;
    use super::super::geometry::push_fg_quad;
    use super::super::geometry::push_page_quad;
    use super::super::images::ImageQuad;
    use super::super::images::clip_image_quad;
    use super::*;

    #[test]
    fn foreground_and_image_uploads_keep_separated_runs_of_the_same_page() {
        let mut foreground = FgGeometry::default();
        let mut images = ImageGeometry::default();
        let clip = ClipRect {
            left: 0.0,
            top: 0.0,
            right: 1.0,
            bottom: 1.0,
        };
        for (index, page) in [2, 2, 3, 2].into_iter().enumerate() {
            push_fg_quad(
                &mut foreground,
                page,
                [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0], [1.0, 1.0]],
                [0.0, 0.0, 1.0, 1.0],
                index as u32,
                false,
            );
            let vertices = clip_image_quad(
                ImageQuad {
                    left: 0.0,
                    top: 0.0,
                    right: 1.0,
                    bottom: 1.0,
                    u0: index as f32 / 4.0,
                    v0: 0.0,
                    u1: 1.0,
                    v1: 1.0,
                },
                clip,
            )
            .unwrap();
            push_page_quad(&mut images, page, &vertices);
        }

        let mut foreground_upload = PageGeometryUpload::default();
        foreground_upload.prepare_batches(&foreground);
        let mut image_upload = PageGeometryUpload::default();
        image_upload.prepare_batches(&images);

        let expected_ranges = [
            PageDrawRange {
                page_index: 2,
                index_start: 0,
                index_count: 12,
            },
            PageDrawRange {
                page_index: 3,
                index_start: 12,
                index_count: 6,
            },
            PageDrawRange {
                page_index: 2,
                index_start: 18,
                index_count: 6,
            },
        ];
        let expected_indices = [
            0, 1, 2, 2, 1, 3, 4, 5, 6, 6, 5, 7, 8, 9, 10, 10, 9, 11, 12, 13, 14, 14, 13, 15,
        ];
        assert_eq!(foreground_upload.ranges, expected_ranges);
        assert_eq!(image_upload.ranges, expected_ranges);
        assert_eq!(foreground_upload.indices, expected_indices);
        assert_eq!(image_upload.indices, expected_indices);
        for index in 0..4 {
            assert_eq!(foreground_upload.vertices[index * 4].color, index as u32);
            assert_eq!(image_upload.vertices[index * 4].uv[0], index as f32 / 4.0);
        }
    }
}
