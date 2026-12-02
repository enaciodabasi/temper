// Reads an array after release() freed it: ASan reports heap-use-after-free.
void release(int* p);

int main(int argc, char**) {
    int* values = new int[4]{};
    release(values);
    return values[argc] == 42 ? 1 : 0;
}
