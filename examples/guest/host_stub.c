/* Link-time only: makes tutorial_present a dynamic import of the guest. */
void tutorial_present(const void *rgba, unsigned width, unsigned height)
{
    (void)rgba;
    (void)width;
    (void)height;
}